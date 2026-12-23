//! Diff revision frames (upstream `packages/protocol/src/binary-frames/diff.ts`).
//!
//! Layout: `[opcode u8][slot u8][version u8 = 1][revision varint][payload...]`. The slot comes
//! from a successful `diff.subscribe.response`. One revision is a `Begin`, any number of
//! `Bodies` and an `End`, which commits it. Opcodes `0x40..=0x4f` are reserved for diffs.
//!
//! Integers are little-endian base-128 varints and strings are a varint byte length followed
//! by UTF-8.

use crate::checkout::{
    DiffFileStatus, DiffHunk, DiffLine, DiffLineType, HighlightToken, ParsedDiffFile,
};
use crate::json::RequiredNullable;
use crate::{DiffError, DiffErrorCode};

const BEGIN: u8 = 0x40;
const BODIES: u8 = 0x41;
const END: u8 = 0x42;
const VERSION: u8 = 1;
const HAS_RUNS: u8 = 0x80;
const MAX_SAFE_INTEGER: u64 = (1 << 53) - 1;

/// Upstream `DIFF_HIGHLIGHT_STYLES`; index 0 is no style.
const STYLES: [&str; 22] = [
    "keyword",
    "comment",
    "string",
    "number",
    "literal",
    "function",
    "definition",
    "class",
    "type",
    "tag",
    "attribute",
    "property",
    "variable",
    "operator",
    "punctuation",
    "regexp",
    "escape",
    "meta",
    "heading",
    "link",
    "diffAddition",
    "diffDeletion",
];

/// Whether `byte` (the first byte of a binary message) is a diff frame opcode.
pub const fn is_diff_opcode(byte: u8) -> bool {
    matches!(byte, BEGIN..=END)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DiffChange {
    Added,
    Modified,
    Deleted,
    Renamed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DiffEntry {
    pub path: String,
    pub old_path: Option<String>,
    pub change: DiffChange,
    pub binary: bool,
    pub additions: u64,
    pub deletions: u64,
    /// Whether this revision carries the file's hunks. A text file without them keeps the
    /// hunks of the base revision.
    pub body: bool,
}

impl DiffEntry {
    /// Upstream `materializeDiffFile`.
    pub fn file(&self, hunks: Vec<DiffHunk>, omitted: bool) -> ParsedDiffFile {
        ParsedDiffFile {
            path: self.path.clone(),
            old_path: self.old_path.clone(),
            is_new: self.change == DiffChange::Added,
            is_deleted: self.change == DiffChange::Deleted,
            additions: self.additions as f64,
            deletions: self.deletions as f64,
            hunks,
            status: Some(if self.binary {
                DiffFileStatus::Binary
            } else if omitted {
                DiffFileStatus::TooLarge
            } else {
                DiffFileStatus::Ok
            }),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct DiffBody {
    pub path: String,
    pub hunks: Vec<DiffHunk>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum DiffFrame {
    Begin {
        /// The revision the unsent bodies come from; 0 starts over.
        base_revision: u64,
        base_sha: String,
        head_sha: String,
        merge_base_sha: String,
        entries: Vec<DiffEntry>,
    },
    Bodies {
        files: Vec<DiffBody>,
    },
    End {
        diff_too_large: bool,
        /// Paths of the text files too large to send.
        omitted: Vec<String>,
        error: Option<DiffError>,
    },
}

#[derive(Default)]
struct Writer(Vec<u8>);

impl Writer {
    fn uint(&mut self, mut value: u64) {
        while value >= 0x80 {
            self.0.push(value as u8 | 0x80);
            value >>= 7;
        }
        self.0.push(value as u8);
    }

    fn str(&mut self, value: &str) {
        self.uint(value.len() as u64);
        self.0.extend_from_slice(value.as_bytes());
    }

    fn body(&mut self, path: &str, hunks: &[DiffHunk]) {
        self.str(path);
        self.uint(hunks.len() as u64);
        for hunk in hunks {
            for number in [
                hunk.old_start,
                hunk.old_count,
                hunk.new_start,
                hunk.new_count,
            ] {
                self.uint(number as u64);
            }
            self.uint(hunk.lines.len() as u64);
            for line in &hunk.lines {
                self.line(line);
            }
        }
    }

    fn line(&mut self, line: &DiffLine) {
        let kind = match line.r#type {
            DiffLineType::Context => 0,
            DiffLineType::Add => 1,
            DiffLineType::Remove => 2,
            DiffLineType::Header => 3,
        };
        let runs = line.tokens.as_deref();
        self.0
            .push(kind | if runs.is_some() { HAS_RUNS } else { 0 });
        self.str(&line.content);
        let runs: Vec<_> = runs
            .unwrap_or_default()
            .iter()
            .filter(|token| !token.text.is_empty())
            .collect();
        self.uint(runs.len() as u64);
        for token in runs {
            let style = token
                .style
                .as_option()
                .and_then(|style| STYLES.iter().position(|known| known == style))
                .map_or(0, |index| index + 1);
            self.0.push(style as u8);
            self.uint(token.text.encode_utf16().count() as u64);
        }
    }
}

fn header(opcode: u8, slot: u8, revision: u64) -> Writer {
    let mut writer = Writer(vec![opcode, slot, VERSION]);
    writer.uint(revision);
    writer
}

pub fn encode_diff_frame(slot: u8, revision: u64, frame: &DiffFrame) -> Vec<u8> {
    match frame {
        DiffFrame::Begin {
            base_revision,
            base_sha,
            head_sha,
            merge_base_sha,
            entries,
        } => {
            let mut writer = header(BEGIN, slot, revision);
            writer.uint(*base_revision);
            for sha in [base_sha, head_sha, merge_base_sha] {
                writer.str(sha);
            }
            writer.uint(entries.len() as u64);
            for entry in entries {
                writer.str(&entry.path);
                writer.str(entry.old_path.as_deref().unwrap_or_default());
                writer.0.push(entry.change as u8);
                writer.0.push(u8::from(entry.binary));
                writer.uint(entry.additions);
                writer.uint(entry.deletions);
                writer.0.push(u8::from(entry.body && !entry.binary));
            }
            writer.0
        }
        DiffFrame::Bodies { files } => encode_diff_bodies(
            slot,
            revision,
            files
                .iter()
                .map(|file| (file.path.as_str(), file.hunks.as_slice())),
        ),
        DiffFrame::End {
            diff_too_large,
            omitted,
            error,
        } => {
            let mut writer = header(END, slot, revision);
            writer.0.push(u8::from(*diff_too_large));
            writer.uint(omitted.len() as u64);
            for path in omitted {
                writer.str(path);
            }
            writer
                .0
                .push(error.as_ref().map_or(0, |error| error.code as u8 + 1));
            writer.str(error.as_ref().map_or("", |error| &error.message));
            writer.0
        }
    }
}

/// A [`DiffFrame::Bodies`] frame of borrowed `(path, hunks)` pairs.
pub fn encode_diff_bodies<'a>(
    slot: u8,
    revision: u64,
    files: impl ExactSizeIterator<Item = (&'a str, &'a [DiffHunk])>,
) -> Vec<u8> {
    let mut writer = header(BODIES, slot, revision);
    writer.uint(files.len() as u64);
    for (path, hunks) in files {
        writer.body(path, hunks);
    }
    writer.0
}

/// The bytes one file adds to a [`DiffFrame::Bodies`] frame.
pub fn diff_body_size(path: &str, hunks: &[DiffHunk]) -> usize {
    let mut writer = Writer::default();
    writer.body(path, hunks);
    writer.0.len()
}

type Decoded<T> = Result<T, &'static str>;

struct Reader<'a>(&'a [u8]);

impl<'a> Reader<'a> {
    fn byte(&mut self) -> Decoded<u8> {
        let (&byte, rest) = self.0.split_first().ok_or("truncated diff frame")?;
        self.0 = rest;
        Ok(byte)
    }

    fn uint(&mut self) -> Decoded<u64> {
        let mut value = 0u64;
        for index in 0..8 {
            let byte = self.byte()?;
            value |= u64::from(byte & 0x7f) << (7 * index);
            if value > MAX_SAFE_INTEGER {
                return Err("integer overflow");
            }
            if byte < 0x80 {
                return Ok(value);
            }
        }
        Err("invalid varint")
    }

    /// A count can never exceed the bytes left, so it is safe to allocate for.
    fn count(&mut self) -> Decoded<usize> {
        usize::try_from(self.uint()?)
            .ok()
            .filter(|count| *count <= self.0.len())
            .ok_or("count exceeds frame")
    }

    fn str(&mut self) -> Decoded<&'a str> {
        let size = self.count()?;
        let (value, rest) = self.0.split_at(size);
        self.0 = rest;
        std::str::from_utf8(value).map_err(|_| "invalid UTF-8")
    }

    fn string(&mut self) -> Decoded<String> {
        self.str().map(str::to_owned)
    }

    fn flag(&mut self) -> Decoded<bool> {
        match self.byte()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err("unknown flags"),
        }
    }

    fn list<T>(&mut self, mut item: impl FnMut(&mut Self) -> Decoded<T>) -> Decoded<Vec<T>> {
        (0..self.count()?).map(|_| item(self)).collect()
    }

    fn entry(&mut self) -> Decoded<DiffEntry> {
        let path = self.string()?;
        let old_path = Some(self.string()?).filter(|path| !path.is_empty());
        let change = match self.byte()? {
            0 => DiffChange::Added,
            1 => DiffChange::Modified,
            2 => DiffChange::Deleted,
            3 => DiffChange::Renamed,
            _ => return Err("unknown enum value"),
        };
        let binary = self.flag()?;
        let additions = self.uint()?;
        let deletions = self.uint()?;
        let body = self.flag()?;
        if binary && body {
            return Err("invalid entry body");
        }
        Ok(DiffEntry {
            path,
            old_path,
            change,
            binary,
            additions,
            deletions,
            body,
        })
    }

    fn hunk(&mut self) -> Decoded<DiffHunk> {
        Ok(DiffHunk {
            old_start: self.uint()? as f64,
            old_count: self.uint()? as f64,
            new_start: self.uint()? as f64,
            new_count: self.uint()? as f64,
            lines: self.list(Self::line)?,
        })
    }

    fn line(&mut self) -> Decoded<DiffLine> {
        let flags = self.byte()?;
        let r#type = match flags & !HAS_RUNS {
            0 => DiffLineType::Context,
            1 => DiffLineType::Add,
            2 => DiffLineType::Remove,
            3 => DiffLineType::Header,
            _ => return Err("unknown enum value"),
        };
        let content = self.string()?;
        let runs = self.list(|reader| Ok((reader.byte()?, reader.uint()?)))?;
        let tokens = if flags & HAS_RUNS != 0 {
            Some(tokens(&content, &runs)?)
        } else if runs.is_empty() {
            None
        } else {
            return Err("runs without flag");
        };
        Ok(DiffLine {
            r#type,
            content,
            tokens,
        })
    }
}

/// Upstream `runsToTokens`. Run lengths count UTF-16 units and must cover the line.
fn tokens(content: &str, runs: &[(u8, u64)]) -> Decoded<Vec<HighlightToken>> {
    let mut rest = content;
    let mut tokens = Vec::with_capacity(runs.len());
    for (style, length) in runs {
        if *length == 0 {
            return Err("invalid run length");
        }
        let mut left = *length;
        let mut end = 0;
        for character in rest.chars() {
            if left == 0 {
                break;
            }
            // A run that would split a surrogate pair takes the whole character.
            left = left.saturating_sub(character.len_utf16() as u64);
            end += character.len_utf8();
        }
        if left > 0 {
            return Err("runs do not cover line");
        }
        let (text, remaining) = rest.split_at(end);
        rest = remaining;
        tokens.push(HighlightToken {
            text: text.to_owned(),
            style: RequiredNullable::from(
                usize::from(*style)
                    .checked_sub(1)
                    .and_then(|index| STYLES.get(index))
                    .map(|style| (*style).to_owned()),
            ),
        });
    }
    if !rest.is_empty() {
        return Err("runs do not cover line");
    }
    Ok(tokens)
}

/// The slot of a diff frame, which routes it without decoding the rest.
pub fn diff_frame_slot(bytes: &[u8]) -> Option<u8> {
    match bytes {
        [opcode, slot, ..] if is_diff_opcode(*opcode) => Some(*slot),
        _ => None,
    }
}

/// Decodes a diff frame into its slot, revision and content.
pub fn decode_diff_frame(bytes: &[u8]) -> Result<(u8, u64, DiffFrame), &'static str> {
    let mut reader = Reader(bytes);
    let opcode = reader.byte()?;
    let slot = reader.byte()?;
    if reader.byte()? != VERSION {
        return Err("unknown diff version");
    }
    let revision = reader.uint()?;
    let frame = match opcode {
        BEGIN => DiffFrame::Begin {
            base_revision: reader.uint()?,
            base_sha: reader.string()?,
            head_sha: reader.string()?,
            merge_base_sha: reader.string()?,
            entries: reader.list(Reader::entry)?,
        },
        BODIES => DiffFrame::Bodies {
            files: reader.list(|reader| {
                Ok(DiffBody {
                    path: reader.string()?,
                    hunks: reader.list(Reader::hunk)?,
                })
            })?,
        },
        END => {
            let diff_too_large = reader.flag()?;
            let omitted = reader.list(Reader::string)?;
            let code = match reader.byte()? {
                0 => None,
                1 => Some(DiffErrorCode::NotGitRepo),
                2 => Some(DiffErrorCode::RefNotFound),
                3 => Some(DiffErrorCode::InvalidCompare),
                4 => Some(DiffErrorCode::TooManySubscriptions),
                5 => Some(DiffErrorCode::Unknown),
                _ => return Err("unknown enum value"),
            };
            let message = reader.string()?;
            DiffFrame::End {
                diff_too_large,
                omitted,
                error: code.map(|code| DiffError { code, message }),
            }
        }
        _ => return Err("unknown diff opcode"),
    };
    if !reader.0.is_empty() {
        return Err("trailing bytes");
    }
    Ok((slot, revision, frame))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(
        r#type: DiffLineType,
        content: &str,
        tokens: Option<&[(&str, Option<&str>)]>,
    ) -> DiffLine {
        DiffLine {
            r#type,
            content: content.into(),
            tokens: tokens.map(|tokens| {
                tokens
                    .iter()
                    .map(|(text, style)| HighlightToken {
                        text: (*text).into(),
                        style: RequiredNullable::from(style.map(str::to_owned)),
                    })
                    .collect()
            }),
        }
    }

    fn frames() -> Vec<DiffFrame> {
        vec![
            DiffFrame::Begin {
                base_revision: 299,
                base_sha: "a".repeat(40),
                head_sha: String::new(),
                merge_base_sha: "b".into(),
                entries: vec![
                    DiffEntry {
                        path: "新.rs".into(),
                        old_path: Some("old.rs".into()),
                        change: DiffChange::Renamed,
                        binary: false,
                        additions: 1234,
                        deletions: 0,
                        body: true,
                    },
                    DiffEntry {
                        path: "a.png".into(),
                        old_path: None,
                        change: DiffChange::Deleted,
                        binary: true,
                        additions: 0,
                        deletions: 0,
                        body: false,
                    },
                ],
            },
            DiffFrame::Bodies {
                files: vec![DiffBody {
                    path: "新.rs".into(),
                    hunks: vec![DiffHunk {
                        old_start: 1.0,
                        old_count: 1.0,
                        new_start: 200.0,
                        new_count: 2.0,
                        lines: vec![
                            line(DiffLineType::Header, "@@ -1 +200,2 @@", None),
                            line(DiffLineType::Context, "", Some(&[])),
                            line(
                                DiffLineType::Add,
                                "let 😀 = 1",
                                Some(&[
                                    ("let", Some("keyword")),
                                    (" 😀 = ", None),
                                    ("1", Some("number")),
                                ]),
                            ),
                            line(DiffLineType::Remove, "x", None),
                        ],
                    }],
                }],
            },
            DiffFrame::End {
                diff_too_large: true,
                omitted: vec!["big".into()],
                error: None,
            },
            DiffFrame::End {
                diff_too_large: false,
                omitted: vec![],
                error: Some(DiffError {
                    code: DiffErrorCode::RefNotFound,
                    message: "Revision not found: x".into(),
                }),
            },
        ]
    }

    #[test]
    fn frames_round_trip_and_reject_every_truncation() {
        for frame in frames() {
            let bytes = encode_diff_frame(7, 300, &frame);
            assert_eq!(diff_frame_slot(&bytes), Some(7));
            assert_eq!(decode_diff_frame(&bytes), Ok((7, 300, frame)));
            for end in 0..bytes.len() {
                assert!(decode_diff_frame(&bytes[..end]).is_err());
            }
            let mut extra = bytes;
            extra.push(0);
            assert_eq!(decode_diff_frame(&extra), Err("trailing bytes"));
        }
    }

    #[test]
    fn the_layout_matches_upstream() {
        // upstream encodeDiffFrame of the same End and Bodies frames.
        assert_eq!(
            encode_diff_frame(
                3,
                300,
                &DiffFrame::End {
                    diff_too_large: true,
                    omitted: vec!["a".into()],
                    error: Some(DiffError {
                        code: DiffErrorCode::Unknown,
                        message: "x".into(),
                    }),
                }
            ),
            [0x42, 3, 1, 0xac, 0x02, 1, 1, 1, b'a', 5, 1, b'x']
        );
        let body = DiffFrame::Bodies {
            files: vec![DiffBody {
                path: "p".into(),
                hunks: vec![DiffHunk {
                    old_start: 1.0,
                    old_count: 0.0,
                    new_start: 1.0,
                    new_count: 1.0,
                    lines: vec![line(
                        DiffLineType::Add,
                        "é",
                        Some(&[("é", Some("comment"))]),
                    )],
                }],
            }],
        };
        let bytes = encode_diff_frame(0, 1, &body);
        assert_eq!(
            bytes,
            [
                0x41, 0, 1, 1, 1, 1, b'p', 1, 1, 0, 1, 1, 1, 0x81, 2, 0xc3, 0xa9, 1, 2, 1
            ]
        );
        let DiffFrame::Bodies { files } = body else {
            unreachable!()
        };
        assert_eq!(diff_body_size("p", &files[0].hunks), bytes.len() - 5);
    }

    #[test]
    fn runs_must_cover_the_line() {
        for runs in [&[(1, 1)][..], &[(1, 3)], &[(1, 0), (1, 2)]] {
            assert!(tokens("ab", runs).is_err());
        }
        // Unknown styles are shown without one.
        assert!(tokens("ab", &[(200, 2)]).unwrap()[0].style.is_null());
    }
}
