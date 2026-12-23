//! Syntax colors for the lines of a diff (upstream `server/utils/diff-highlighter.ts` over the
//! `@getpaseo/highlight` package). Whole files are read, so a hunk inside a comment or a string is
//! colored as such.

use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::ops::Range;
use std::path::Path;

use paseo_protocol::checkout::HighlightToken;
use paseo_protocol::{DiffFileStatus, DiffHunk, DiffLine, DiffLineType, ParsedDiffFile};
use rune_highlights::{Highlighter, Lang, Token};

use super::snapshot::GitCli;

const MAX_SOURCE_BYTES: usize = 768 * 1024;
const MAX_LINE_CHARS: usize = 10_000;
/// How much source text is read from Git at a time.
const BATCH_BYTES: usize = 16 * 1024 * 1024;

/// Upstream `languageForFile`.
fn language(path: &str) -> Option<Lang> {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let lower = name.to_ascii_lowercase();
    let known = match lower.as_str() {
        "dockerfile" => "dockerfile",
        "makefile" | "gnumakefile" => "makefile",
        "justfile" => "just",
        _ => match name {
            "Gemfile" | "Rakefile" | "Guardfile" | "Capfile" | "Podfile" | "Vagrantfile"
            | "Brewfile" | "Berksfile" | "Thorfile" | "Fastfile" | "Appfile" | "Dangerfile" => {
                "ruby"
            }
            "CMakeLists.txt" => "cmake",
            _ => match lower.rsplit_once('.')?.1 {
                "h" => "cpp",
                "rbw" | "rake" | "gemspec" | "ru" | "jbuilder" | "podspec" | "thor" => "ruby",
                "conf" => "ini",
                "patch" => "diff",
                "sty" | "cls" => "latex",
                extension => extension,
            },
        },
    };
    Lang::from_name(known).filter(|lang| *lang != Lang::PLAIN)
}

/// Upstream `ROLE_SCOPES`.
fn style(token: Token) -> Option<&'static str> {
    Some(match token.name() {
        "keyword"
        | "keyword.control"
        | "keyword.declaration"
        | "keyword.import"
        | "keyword.operator" => "keyword",
        "comment" | "comment.doc" | "predictive" | "hint" => "comment",
        "string" | "string.special" | "text.literal" => "string",
        "number" => "number",
        "boolean" | "constant" | "constant.builtin" | "string.special.symbol" | "variant" => {
            "literal"
        }
        "function" | "function.method" => "function",
        "function.definition" => "definition",
        "constructor" | "type.class" | "selector.class" | "tag.component.jsx" => "class",
        "type" | "type.builtin" | "type.jsdoc" | "enum" | "namespace" => "type",
        "tag" | "tag.jsx" | "selector" => "tag",
        "attribute" | "attribute.jsx" | "selector.id" => "attribute",
        "property" | "property.json_key" => "property",
        "variable" | "variable.parameter" | "variable.special" | "variable.jsdoc" | "primary" => {
            "variable"
        }
        "operator" => "operator",
        name if name.split('.').next() == Some("punctuation") => "punctuation",
        "string.regex" => "regexp",
        "string.escape" => "escape",
        "preproc" | "label" | "tag.doctype" | "keyword.jsdoc" | "selector.pseudo" => "meta",
        "title" => "heading",
        "link_text" | "link_uri" => "link",
        "diff.plus" => "diffAddition",
        "diff.minus" => "diffDeletion",
        _ => return None,
    })
}

fn is_long(line: &str) -> bool {
    line.len() > MAX_LINE_CHARS && line.encode_utf16().count() > MAX_LINE_CHARS
}

fn is_too_large(source: &str) -> bool {
    source.len() > MAX_SOURCE_BYTES || source.split('\n').any(is_long)
}

/// One side of a file, highlighted.
struct Source {
    text: String,
    /// The number of the first line of `text`.
    first: usize,
    /// Where each line is in `text`.
    lines: Vec<Range<usize>>,
    runs: Vec<(Range<usize>, &'static str)>,
}

impl Source {
    fn new(highlighter: &mut Highlighter, lang: Lang, text: String, first: usize) -> Self {
        let mut start = 0;
        let lines: Vec<_> = text
            .split('\n')
            .map(|line| {
                let range = start..start + line.len();
                start = range.end + 1;
                range
            })
            .collect();
        let runs = if lang.name() == "diff" {
            // The marks color whole lines.
            lines
                .iter()
                .filter_map(|range| {
                    let line = &text[range.clone()];
                    let style = match line.as_bytes().first()? {
                        b'+' => "diffAddition",
                        b'-' => "diffDeletion",
                        _ if line.starts_with("@@") => "meta",
                        _ => return None,
                    };
                    Some((range.clone(), style))
                })
                .collect()
        } else {
            highlighter
                .highlight(lang, &text)
                .into_iter()
                .filter_map(|(range, token)| {
                    let style = style(token)?;
                    // The lexer adds the whitespace around a token to it. Only text keeps it.
                    if matches!(style, "comment" | "string" | "regexp" | "heading") {
                        return Some((range, style));
                    }
                    let blank = |character| matches!(character, ' ' | '\t' | '\r');
                    let code = text[range.clone()].trim_end_matches(blank);
                    let end = range.start + code.len();
                    let start = end - code.trim_start_matches(blank).len();
                    Some((start..end, style))
                })
                .collect()
        };
        Self {
            text,
            first,
            lines,
            runs,
        }
    }

    /// The tokens of a line when they spell `content`.
    fn tokens(&self, number: usize, content: &str) -> Option<Vec<HighlightToken>> {
        let line = self.lines.get(number.checked_sub(self.first)?)?;
        let found = &self.text[line.clone()];
        // Git can normalize the line ends that the working tree has.
        if found.strip_suffix('\r').unwrap_or(found) != content && found != content {
            return None;
        }
        let end = line.start + content.len();
        let mut tokens: Vec<HighlightToken> = Vec::new();
        let mut push = |range: Range<usize>, style: Option<&str>| {
            let text = &self.text[range];
            if text.is_empty() {
                return;
            }
            match tokens.last_mut() {
                Some(last) if last.style.0.as_deref() == style => last.text.push_str(text),
                _ => tokens.push(token(text, style)),
            }
        };
        let mut written = line.start;
        let next = self.runs.partition_point(|(run, _)| run.end <= line.start);
        for (run, style) in &self.runs[next..] {
            if run.start >= end {
                break;
            }
            let run = run.start.max(written)..run.end.min(end);
            push(written..run.start, None);
            push(run.clone(), Some(style));
            written = run.end;
        }
        push(written..end, None);
        if tokens.is_empty() {
            tokens.push(token("", None));
        }
        Some(tokens)
    }
}

fn token(text: &str, style: Option<&str>) -> HighlightToken {
    HighlightToken {
        text: text.to_owned(),
        style: style.map(str::to_owned).into(),
    }
}

/// The lines of the hunks that `side` has, with their numbers.
fn numbered(
    hunks: &mut [DiffHunk],
    side: DiffLineType,
) -> impl Iterator<Item = (usize, &mut DiffLine)> {
    hunks.iter_mut().flat_map(move |hunk| {
        let start = if side == DiffLineType::Add {
            hunk.new_start
        } else {
            hunk.old_start
        };
        hunk.lines
            .iter_mut()
            .filter(move |line| line.r#type == side || line.r#type == DiffLineType::Context)
            .enumerate()
            .map(move |(index, line)| (start as usize + index, line))
    })
}

/// What the hunks tell about a side whose file cannot be read.
fn reconstruct(hunks: &mut [DiffHunk], side: DiffLineType) -> Option<(String, usize)> {
    let lines: BTreeMap<usize, &str> = numbered(hunks, side)
        .map(|(number, line)| (number, line.content.as_str()))
        .collect();
    let (Some((first, _)), Some((last, _))) = (lines.first_key_value(), lines.last_key_value())
    else {
        return Some((String::new(), 1));
    };
    // Hunks can be far apart.
    let gaps = last - first;
    if gaps + lines.values().map(|line| line.len()).sum::<usize>() > MAX_SOURCE_BYTES {
        return None;
    }
    let text: Vec<_> = (*first..=*last)
        .map(|number| lines.get(&number).copied().unwrap_or_default())
        .collect();
    Some((text.join("\n"), *first))
}

/// Colors the lines of `file`, given what its sides hold.
fn apply(
    highlighter: &mut Highlighter,
    lang: Lang,
    file: &mut ParsedDiffFile,
    old: Option<String>,
    new: Option<String>,
) {
    let mut source = |text: Option<String>, side| {
        let whole = text
            .filter(|text| !is_too_large(text))
            .map(|text| (text, 1));
        let (text, first) = whole.or_else(|| reconstruct(&mut file.hunks, side))?;
        Some(Source::new(highlighter, lang, text, first))
    };
    let (Some(old), Some(new)) = (
        source(old, DiffLineType::Remove),
        source(new, DiffLineType::Add),
    ) else {
        return;
    };
    // Lines that both sides have look as they do in the new file.
    for (side, source) in [(DiffLineType::Remove, old), (DiffLineType::Add, new)] {
        for (number, line) in numbered(&mut file.hunks, side) {
            if line.r#type == side || side == DiffLineType::Add {
                line.tokens = source.tokens(number, &line.content);
            }
        }
    }
}

/// The text of a file in the working tree, or the target of a link.
fn read_worktree(path: &Path) -> Option<String> {
    let metadata = fs::symlink_metadata(path).ok()?;
    let bytes = if metadata.is_symlink() {
        fs::read_link(path)
            .ok()?
            .into_os_string()
            .into_encoded_bytes()
    } else if metadata.is_file() && metadata.len() <= MAX_SOURCE_BYTES as u64 {
        fs::read(path).ok()?
    } else {
        return None;
    };
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The text of blobs named `revision:path`, without those that are missing or too large.
fn read_blobs(git: &GitCli, specs: &[String]) -> HashMap<String, String> {
    let mut found = HashMap::new();
    // The batch protocol has one name per line.
    let specs: Vec<_> = specs.iter().filter(|spec| !spec.contains('\n')).collect();
    if specs.is_empty() {
        return found;
    }
    let names = specs
        .iter()
        .map(|spec| format!("{spec}\n"))
        .collect::<String>();
    let Some(sizes) = git.run_with_input(&["cat-file", "--batch-check"], Some(names.as_bytes()))
    else {
        return found;
    };
    let mut batch: Vec<(&String, &str, usize)> = Vec::new();
    let mut batched = 0;
    let mut read = |batch: &mut Vec<(&String, &str, usize)>| {
        let ids: String = batch.iter().map(|(_, id, _)| format!("{id}\n")).collect();
        let Some(output) = git.bytes_with_input(&["cat-file", "--batch"], ids.as_bytes()) else {
            batch.clear();
            return;
        };
        let mut rest = output.as_slice();
        for (spec, _, size) in batch.drain(..) {
            let Some(header) = rest.iter().position(|byte| *byte == b'\n') else {
                return;
            };
            let Some(content) = rest.get(header + 1..header + 1 + size) else {
                return;
            };
            found.insert(spec.clone(), String::from_utf8_lossy(content).into_owned());
            rest = rest.get(header + 2 + size..).unwrap_or_default();
        }
    };
    for (spec, line) in specs.into_iter().zip(sizes.stdout.lines()) {
        let mut fields = line.split(' ');
        let (Some(id), Some("blob"), Some(size), None) =
            (fields.next(), fields.next(), fields.next(), fields.next())
        else {
            continue;
        };
        let Some(size) = size.parse().ok().filter(|size| *size <= MAX_SOURCE_BYTES) else {
            continue;
        };
        batch.push((spec, id, size));
        batched += size;
        if batched >= BATCH_BYTES {
            read(&mut batch);
            batched = 0;
        }
    }
    if !batch.is_empty() {
        read(&mut batch);
    }
    found
}

/// Colors the lines of `files`, which compare the revision `base` with `head`, or with the
/// working tree.
pub(super) fn highlight(
    git: &GitCli,
    files: &mut [ParsedDiffFile],
    base: &str,
    head: Option<&str>,
) {
    let mut files: Vec<_> = files
        .iter_mut()
        .filter(|file| file.status == Some(DiffFileStatus::Ok))
        .filter(|file| {
            let mut lines = file.hunks.iter().flat_map(|hunk| &hunk.lines).peekable();
            lines.peek().is_some() && !lines.any(|line| is_long(&line.content))
        })
        .filter_map(|file| Some((language(&file.path)?, file)))
        .collect();
    let old = |file: &ParsedDiffFile| {
        let path = file.old_path.as_ref().unwrap_or(&file.path);
        (!file.is_new).then(|| format!("{base}:{path}"))
    };
    let new = |file: &ParsedDiffFile| {
        head.filter(|_| !file.is_deleted)
            .map(|head| format!("{head}:{}", file.path))
    };
    let specs: Vec<_> = files
        .iter()
        .flat_map(|(_, file)| [old(file), new(file)])
        .flatten()
        .collect();
    let blobs = read_blobs(git, &specs);
    let mut highlighter = Highlighter::new();
    for (lang, file) in &mut files {
        let blob = |spec: Option<String>| spec.and_then(|spec| blobs.get(&spec).cloned());
        let before = blob(old(file));
        let after = match head {
            Some(_) => blob(new(file)),
            None => read_worktree(&git.cwd().join(&file.path)),
        };
        apply(&mut highlighter, *lang, file, before, after);
    }
}

/// Leaves the lines without their colors.
pub(super) fn strip(files: &mut [ParsedDiffFile]) {
    for line in files
        .iter_mut()
        .flat_map(|file| &mut file.hunks)
        .flat_map(|hunk| &mut hunk.lines)
    {
        line.tokens = None;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn styles(path: &str, text: &str) -> Vec<(String, Option<String>)> {
        let lang = language(path).unwrap();
        let source = Source::new(&mut Highlighter::new(), lang, text.to_owned(), 1);
        text.split('\n')
            .enumerate()
            .flat_map(|(index, line)| source.tokens(index + 1, line).unwrap())
            .map(|token| (token.text, token.style.0))
            .collect()
    }

    #[test]
    fn files_are_colored_by_their_name() {
        for (path, name) in [
            ("src/a.ts", "typescript"),
            ("include/a.h", "cpp"),
            ("app/Gemfile", "ruby"),
            ("docker/DOCKERFILE", "dockerfile"),
            ("GNUmakefile", "makefile"),
            ("app/CMakeLists.txt", "cmake"),
            ("fix.patch", "diff"),
        ] {
            assert_eq!(language(path).map(Lang::name), Some(name), "{path}");
        }
        for path in [
            "a.xyz",
            "a.txt",
            "src/ts",
            "gemfile",
            "Gemfile.lock",
            "noext",
        ] {
            assert_eq!(language(path), None, "{path}");
        }
    }

    /// Upstream `highlighter.test.ts`.
    #[test]
    fn tokens_have_the_roles_upstream_gives_them() {
        let code = "// note\nexport function greet(name: string) { return Math.max(name.length, \
                    42); }\nclass A {}\nconst r = /a+/g; const t = \"a\\n\"; const ok = true;";
        for (path, code, expected) in [
            (
                "a.ts",
                code,
                &[
                    ("// note", Some("comment")),
                    ("export", Some("keyword")),
                    ("greet", Some("function")),
                    ("name", Some("variable")),
                    ("string", Some("type")),
                    ("length", Some("property")),
                    ("42", Some("number")),
                    ("(", Some("punctuation")),
                    ("A", Some("class")),
                    ("=", Some("operator")),
                    ("/a+/g", Some("regexp")),
                    ("\\n", Some("escape")),
                    ("true", Some("literal")),
                ][..],
            ),
            (
                "view.tsx",
                "const el = <HeaderBadge title=\"x\"><div>hi</div></HeaderBadge>;",
                &[
                    ("HeaderBadge", Some("class")),
                    ("div", Some("tag")),
                    ("title", Some("attribute")),
                    ("hi", None),
                ],
            ),
            (
                "README.md",
                "# Head\n[x](http://a.b)",
                &[("# Head", Some("heading")), ("http://a.b", Some("link"))],
            ),
            (
                "a.diff",
                "@@ -1 +1 @@\n-old\n+new\n same",
                &[
                    ("@@ -1 +1 @@", Some("meta")),
                    ("-old", Some("diffDeletion")),
                    ("+new", Some("diffAddition")),
                    (" same", None),
                ],
            ),
        ] {
            let tokens = styles(path, code);
            for (text, style) in expected {
                let found = tokens.iter().find(|(found, _)| found == text);
                let found = found.unwrap_or_else(|| panic!("{text} in {tokens:?}"));
                assert_eq!(found.1.as_deref(), *style, "{text}");
            }
        }
        assert_eq!(
            styles("a.ts", "const a = 1;")[..3],
            [
                ("const".to_owned(), Some("keyword".to_owned())),
                (" ".to_owned(), None),
                ("a".to_owned(), Some("variable".to_owned())),
            ]
        );
    }

    #[test]
    fn both_sides_are_read_beyond_the_hunk() {
        let mut file: ParsedDiffFile = serde_json::from_value(serde_json::json!({
            "path": "a.rs", "isNew": false, "isDeleted": false, "additions": 1, "deletions": 1,
            "status": "ok",
            "hunks": [{
                "oldStart": 3, "newStart": 2, "oldCount": 2, "newCount": 2,
                "lines": [
                    {"type":"header","content":"@@ -3,2 +2,2 @@"},
                    {"type":"remove","content":"猫 fn"},
                    {"type":"add","content":"let 猫;"},
                    {"type":"context","content":"*/"},
                ]
            }]
        }))
        .unwrap();
        let styles = |file: &ParsedDiffFile| -> Vec<_> {
            file.hunks[0].lines[1..]
                .iter()
                .map(|line| {
                    let first = &line.tokens.as_ref().unwrap()[0];
                    (first.text.clone(), first.style.0.clone())
                })
                .collect()
        };
        let mut highlighter = Highlighter::new();
        let lang = language("a.rs").unwrap();
        // The old lines are in a comment that starts before the hunk.
        let old = Some("\n/*\n猫 fn\n*/\n".to_owned());
        let new = Some("\r\nlet 猫;\r\n*/\r\n".to_owned());
        apply(&mut highlighter, lang, &mut file, old, new);
        let colored = styles(&file);
        assert_eq!(colored[0], ("猫 fn".into(), Some("comment".into())));
        assert_eq!(colored[1], ("let".into(), Some("keyword".into())));
        assert_eq!(colored[2].1.as_deref(), Some("operator"));
        assert!(file.hunks[0].lines[0].tokens.is_none());

        // Without the files only the hunk itself counts.
        apply(&mut highlighter, lang, &mut file, None, None);
        assert_eq!(styles(&file)[1], ("let".into(), Some("keyword".into())));
        assert_ne!(styles(&file)[0].1.as_deref(), Some("comment"));

        // A file that changed since Git read it stays plain.
        apply(
            &mut highlighter,
            lang,
            &mut file,
            None,
            Some("other".into()),
        );
        assert!(file.hunks[0].lines[2].tokens.is_none());
    }
}
