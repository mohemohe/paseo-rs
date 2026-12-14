//! Byte ranges for Rune's editor and provider-command matching from Paseo's
//! file-mention-autocomplete, agent-command-autocomplete and search/text-match.
use paseo_protocol::{AgentSlashCommand, SlashCommandKind};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Kind {
    File,
    Command,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Token {
    pub kind: Kind,
    pub start: usize,
    pub end: usize,
    pub query: String,
}

fn whitespace(ch: char) -> bool {
    ch.is_whitespace() || ch == '\u{feff}'
}

pub(crate) fn token(text: &str, caret: usize) -> Option<Token> {
    let end = caret.min(text.len());
    let prefix = text.get(..end)?;
    let word = prefix.rsplit(whitespace).next()?;
    // An @ inside an email may still belong to a preceding mention, e.g. @org@version.
    let candidate = word.rsplit(['<', '>', '"', '\'']).next()?;
    let mention = candidate.rmatch_indices('@').find(|(i, _)| {
        !candidate[..*i].ends_with(|ch: char| ch.is_ascii_alphanumeric() || matches!(ch, '_' | '+'))
    });
    let (kind, query) = if let Some((index, _)) = mention {
        (Kind::File, &candidate[index + 1..])
    } else {
        let query = word.strip_prefix('/')?;
        if query.contains(['/', '"', '\'']) {
            return None;
        }
        (Kind::Command, query)
    };
    Some(Token {
        kind,
        start: end - query.len() - 1,
        end,
        query: query.to_owned(),
    })
}

/// Return the updated text and the caret immediately after the inserted value.
pub(crate) fn replace(text: &str, token: &Token, value: &str) -> (String, usize) {
    let mut result = text[..token.start].to_owned();
    match token.kind {
        Kind::File => {
            result.push('"');
            result.push_str(&value.replace('"', "\\\""));
            result.push('"');
        }
        Kind::Command => {
            result.push('/');
            result.push_str(value);
            if token.end == text.len() {
                result.push(' ');
            }
        }
    }
    let caret = result.len();
    result.push_str(&text[token.end..]);
    (result, caret)
}

// Provider commands have one searchable field and a slash token cannot contain spaces.
// Compare by tier, then offset and span (in UTF-16 units like the upstream matcher).
pub(crate) fn score(query: &str, name: &str) -> Option<(u8, usize, usize)> {
    if query == name {
        return Some((0, 0, 0));
    }
    let substring = name
        .char_indices()
        .filter_map(|(i, _)| {
            let rest = name[i..].strip_prefix(query)?;
            let boundary = !name[..i].ends_with(|ch: char| ch.is_ascii_alphanumeric());
            let tier = if boundary && !rest.starts_with(|ch: char| ch.is_ascii_alphanumeric()) {
                1
            } else if i == 0 {
                2
            } else if boundary {
                3
            } else {
                4
            };
            Some((tier, name[..i].encode_utf16().count(), 0))
        })
        .min();
    if substring.is_some() {
        return substring;
    }
    // Only the first complete subsequence within one word counts.
    let mut remaining = query;
    let mut first = 0;
    let mut offset = 0;
    for ch in name.chars() {
        if whitespace(ch) {
            remaining = query;
        } else if let Some(rest) = remaining.strip_prefix(ch) {
            if remaining == query {
                first = offset;
            }
            if rest.is_empty() {
                return Some((5, first, offset + ch.len_utf16() - first));
            }
            remaining = rest;
        }
        offset += ch.len_utf16();
    }
    None
}

pub(crate) fn ranked_commands(
    commands: &[AgentSlashCommand],
    token: &Token,
) -> Vec<AgentSlashCommand> {
    let available = commands
        .iter()
        .filter(|cmd| token.start == 0 || cmd.kind == Some(SlashCommandKind::Skill));
    let query = token.query.to_lowercase();
    if query.is_empty() {
        return available.cloned().collect();
    }
    let mut matches: Vec<_> = available
        .filter_map(|cmd| {
            let name = cmd.name.to_lowercase();
            Some((score(&query, &name)?, name, cmd))
        })
        .collect();
    matches.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
    matches.into_iter().map(|(_, _, cmd)| cmd.clone()).collect()
}
