//! Directory search shared by workspace and agent listings.
#![allow(dead_code)] // Pending integration with the two directory filters.

use std::path::{Component, Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum MatchClass {
    Word = 0,
    InsideWord = 1,
    Scattered = 2,
}

impl MatchClass {
    pub fn rank(self) -> u8 {
        self as u8
    }
}

// ECMAScript trim and /\s/ include BOM and exclude NEXT LINE.
pub(super) fn whitespace(c: char) -> bool {
    c == '\u{feff}' || (c != '\u{85}' && c.is_whitespace())
}

pub struct TextQuery {
    tokens: Vec<String>,
}

impl TextQuery {
    pub fn parse(query: &str) -> Option<Self> {
        let tokens: Vec<_> = query
            .to_lowercase()
            .split(whitespace)
            .filter(|token| !token.is_empty())
            .map(str::to_owned)
            .collect();
        (!tokens.is_empty()).then_some(Self { tokens })
    }

    /// Each token needs a match. The weakest of their best matches sets the rank.
    pub fn match_fields<'a>(
        &self,
        fields: impl IntoIterator<Item = &'a str>,
    ) -> Option<MatchClass> {
        let fields: Vec<_> = fields.into_iter().map(str::to_lowercase).collect();
        let mut overall = MatchClass::Word;
        for token in &self.tokens {
            let best = fields
                .iter()
                .filter_map(|field| classify(token, field))
                .min()?;
            overall = overall.max(best);
        }
        Some(overall)
    }
}

fn classify(token: &str, field: &str) -> Option<MatchClass> {
    let mut inside = false;
    // Check overlapping occurrences: a later occurrence may start at a boundary.
    for (index, _) in field.char_indices() {
        if field[index..].starts_with(token) {
            if index == 0 || !field.as_bytes()[index - 1].is_ascii_alphanumeric() {
                return Some(MatchClass::Word);
            }
            inside = true;
        }
    }
    if inside {
        return Some(MatchClass::InsideWord);
    }
    // JS indexes UTF-16 code units and resets the subsequence at whitespace.
    field
        .split(whitespace)
        .any(|word| {
            let mut units = word.encode_utf16();
            token.encode_utf16().all(|unit| units.any(|c| c == unit))
        })
        .then_some(MatchClass::Scattered)
}

fn resolve(raw: &str) -> Option<PathBuf> {
    let path = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else if raw == "~" {
        std::env::home_dir()?
    } else if let Some(rest) = raw
        .strip_prefix("~/")
        .or_else(|| raw.strip_prefix("~\\").filter(|_| cfg!(windows)))
    {
        std::env::home_dir()?.join(rest)
    } else {
        std::env::current_dir().ok()?.join(raw)
    };
    // Node's path.resolve is lexical, including for paths that no longer exist.
    let mut result = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                result.pop();
            }
            Component::CurDir => {}
            other => result.push(other),
        }
    }
    #[cfg(windows)]
    let result = PathBuf::from(result.to_string_lossy().to_lowercase());
    Some(result)
}

pub fn parse_cwd_filter(raw: &str) -> Option<PathBuf> {
    let raw = raw.trim_matches(whitespace);
    if raw.is_empty() {
        return None;
    }
    resolve(raw)
}

pub fn path_matches_cwd_filter(filter: &Path, candidate: &str) -> bool {
    resolve(candidate.trim_matches(whitespace)).is_some_and(|path| path.starts_with(filter))
}

#[cfg(test)]
mod tests {
    use super::*;
    use MatchClass::*;

    #[test]
    fn best_per_token_then_weakest_across_fields() {
        assert!(TextQuery::parse(" \t\u{feff}").is_none());
        let query = TextQuery::parse("  LAB\n\u{feff}Des ").unwrap();
        assert_eq!(
            query.match_fields(["collab", "Label as Design"]),
            Some(Word)
        );
        assert_eq!(query.match_fields(["collab", "Design"]), Some(InsideWord));
        assert_eq!(query.match_fields(["Label", "d-e-s"]), Some(Scattered));
        assert_eq!(query.match_fields(["Label"]), None);
        assert_eq!(
            [Word.rank(), InsideWord.rank(), Scattered.rank()],
            [0, 1, 2]
        );
    }

    #[test]
    fn boundaries_are_ascii_but_subsequences_only_break_on_whitespace() {
        let query = TextQuery::parse("labdes").unwrap();
        assert_eq!(query.match_fields(["Label as Design"]), None);
        assert_eq!(query.match_fields(["Label-Design"]), Some(Scattered));
        assert_eq!(query.match_fields(["lab", "des"]), None);
        assert_eq!(query.match_fields(["labeds"]), None);
        assert_eq!(query.match_fields(["9labdes"]), Some(InsideWord));
        assert_eq!(query.match_fields(["9labdes_ Labdes"]), Some(Word));
        assert_eq!(query.match_fields(["éLABDES"]), Some(Word));
        assert_eq!(
            TextQuery::parse("pasbab")
                .unwrap()
                .match_fields(["paseo-babysit"]),
            Some(Scattered)
        );
    }

    #[test]
    fn cwd_is_lexical_and_component_bounded() {
        assert!(parse_cwd_filter(" \n").is_none());
        let filter = parse_cwd_filter(" ~/repo/ ").unwrap();
        let absolute = std::env::home_dir().unwrap().join("repo");
        assert_eq!(
            filter,
            parse_cwd_filter(absolute.to_str().unwrap()).unwrap()
        );
        assert!(path_matches_cwd_filter(&filter, absolute.to_str().unwrap()));
        assert!(path_matches_cwd_filter(&filter, " ~/other/../repo/src "));
        assert!(!path_matches_cwd_filter(&filter, "~/repo-old"));
        assert!(!path_matches_cwd_filter(&filter, "~/repo/../other"));
        assert!(path_matches_cwd_filter(
            &parse_cwd_filter(".").unwrap(),
            "src"
        ));
    }
}
