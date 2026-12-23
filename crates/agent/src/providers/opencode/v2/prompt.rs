//! How a prompt goes to OpenCode 2: as a prompt with the skills it names, as a command, or as a
//! compaction (upstream `opencode/v2/prompt-input.ts`).

use std::collections::HashSet;

use paseo_protocol::{AgentSlashCommand, SlashCommandKind};
use serde_json::{Value, json};

use crate::prompt::{ClaudePromptBlock, ClaudePromptInput};

#[derive(Debug, PartialEq)]
pub(super) enum Prepared {
    Compact,
    /// The body of a command, with its name.
    Command(Value),
    Prompt(Value),
}

/// Punctuation that ends a sentence, not the name of a skill.
const TRAILING: &[char] = &['.', ',', '!', '?', ';', ':', ')', ']', '}'];

/// The texts of a prompt, each with whether the user wrote it, and its images.
fn split(input: &ClaudePromptInput) -> (Vec<(String, bool)>, Vec<Value>) {
    let blocks = match input {
        ClaudePromptInput::Text(text) => return (vec![(text.clone(), true)], Vec::new()),
        ClaudePromptInput::Blocks(blocks) => blocks,
    };
    let (mut texts, mut files) = (Vec::new(), Vec::new());
    for block in blocks {
        match block {
            ClaudePromptBlock::Text(text) => texts.push((text.clone(), true)),
            ClaudePromptBlock::Attachment(text) => texts.push((text.clone(), false)),
            ClaudePromptBlock::Image { mime_type, data } => {
                files.push(json!({"uri": format!("data:{mime_type};base64,{data}")}));
            }
        }
    }
    (texts, files)
}

/// Whether the prompt may name a command or a skill, so that their list matters.
pub(super) fn names_commands(input: &ClaudePromptInput) -> bool {
    split(input)
        .0
        .iter()
        .any(|(text, own)| *own && text.contains('/'))
}

pub(super) fn prepare(input: &ClaudePromptInput, commands: &[AgentSlashCommand]) -> Prepared {
    let (texts, files) = split(input);
    let written: Vec<&str> = texts
        .iter()
        .filter(|(_, own)| *own)
        .map(|(text, _)| text.as_str())
        .collect();
    let written = written.join("\n");
    // A message that starts with an attachment is no command.
    let leading = texts
        .first()
        .filter(|(_, own)| *own)
        .and_then(|_| written.trim().strip_prefix('/')?.split_whitespace().next())
        .filter(|name| written.trim()[1..].starts_with(name));
    if matches!(leading, Some("compact" | "summarize")) {
        return Prepared::Compact;
    }
    let skills: HashSet<&str> = commands
        .iter()
        .filter(|command| command.kind == Some(SlashCommandKind::Skill))
        .map(|command| command.name.as_str())
        .collect();
    let command = leading.filter(|name| {
        let found = commands.iter().find(|command| command.name == *name);
        found.is_some_and(|command| command.kind != Some(SlashCommandKind::Skill))
    });
    if let Some(name) = command {
        let (text, mentioned) = with_skills(without_command(texts, name), &skills, false);
        let mut body = json!({"name": name, "text": text, "files": files});
        if !mentioned.is_empty() {
            body["skills"] = json!(mentioned);
        }
        return Prepared::Command(body);
    }
    let (text, mentioned) = with_skills(texts, &skills, true);
    let mut body = json!({"text": text, "files": files});
    if !mentioned.is_empty() {
        body["skills"] = json!(mentioned);
    }
    Prepared::Prompt(body)
}

fn without_command(texts: Vec<(String, bool)>, name: &str) -> Vec<(String, bool)> {
    let mut stripped = false;
    let mut rest = Vec::new();
    for (text, own) in texts {
        let text = if own && !stripped {
            let trimmed = text.trim_start();
            if trimmed.is_empty() {
                continue;
            }
            stripped = true;
            let after = trimmed.strip_prefix('/').and_then(|t| t.strip_prefix(name));
            after.map_or_else(|| text.clone(), |after| after.trim_start().to_owned())
        } else {
            text
        };
        if !text.is_empty() {
            rest.push((text, own));
        }
    }
    rest
}

/// A skill in the text, with its range in UTF-16 units.
struct Mention {
    id: String,
    start: usize,
    end: usize,
}

/// Joins the texts, with each `/skill` as `@skill`, and lists the skills. With `alone`, a prompt
/// that only names skills asks to use them.
fn with_skills(
    texts: Vec<(String, bool)>,
    skills: &HashSet<&str>,
    alone: bool,
) -> (String, Vec<Value>) {
    let mut parts = Vec::new();
    let mut found = Vec::new();
    let mut prose = false;
    for (text, own) in texts {
        if !own {
            parts.push((text, own, Vec::new()));
            continue;
        }
        let (text, mentions, other) = rewrite(&text, skills);
        prose |= other;
        for mention in &mentions {
            if !found.contains(&mention.id) {
                found.push(mention.id.clone());
            }
        }
        parts.push((text, own, mentions));
    }
    if alone && !prose && !found.is_empty() {
        let noun = if found.len() == 1 { "skill" } else { "skills" };
        let mut request = Some(format!("Use the {} {noun}.", found.join(", ")));
        let texts: Vec<String> = parts
            .into_iter()
            .filter_map(|(text, own, _)| if own { request.take() } else { Some(text) })
            .collect();
        let skills = found.iter().map(|id| json!({"id": id})).collect();
        return (texts.join("\n"), skills);
    }
    let mut listed = Vec::new();
    let mut offset = 0;
    for (index, (text, _, mentions)) in parts.iter().enumerate() {
        offset += usize::from(index > 0);
        for Mention { id, start, end } in mentions {
            if let Some(index) = found.iter().position(|own| own == id) {
                found.remove(index);
                listed.push(json!({"id": id, "mention": {
                    "start": offset + start, "end": offset + end, "text": format!("@{id}"),
                }}));
            }
        }
        offset += utf16(text);
    }
    let texts: Vec<String> = parts.into_iter().map(|(text, ..)| text).collect();
    (texts.join("\n"), listed)
}

fn utf16(text: &str) -> usize {
    text.encode_utf16().count()
}

/// The text with its skills as `@skill`, and whether it says anything else.
fn rewrite(text: &str, skills: &HashSet<&str>) -> (String, Vec<Mention>, bool) {
    let mut out = String::with_capacity(text.len());
    let (mut mentions, mut prose) = (Vec::new(), false);
    let mut at = 0;
    for (piece, code) in prose_and_code(text) {
        let mut boundary = text[..at]
            .chars()
            .next_back()
            .is_none_or(char::is_whitespace);
        at += piece.len();
        if code {
            out.push_str(piece);
            prose = true;
            continue;
        }
        for word in piece.split_inclusive(char::is_whitespace) {
            let token = word.trim_end_matches(char::is_whitespace);
            let space = &word[token.len()..];
            let name = token.strip_prefix('/').filter(|_| boundary);
            let skill = name.and_then(|name| {
                let short = name.trim_end_matches(TRAILING);
                [name, short].into_iter().find(|name| skills.contains(name))
            });
            if let Some(id) = skill {
                let start = utf16(&out);
                out.push('@');
                out.push_str(id);
                let end = utf16(&out);
                let rest = &token[1 + id.len()..];
                out.push_str(rest);
                prose |= !rest.is_empty();
                mentions.push(Mention {
                    id: id.to_owned(),
                    start,
                    end,
                });
            } else {
                out.push_str(token);
                prose |= !token.is_empty();
            }
            out.push_str(space);
            boundary = true;
        }
    }
    (out, mentions, prose)
}

/// The text cut into prose and Markdown code, where a slash names nothing.
fn prose_and_code(text: &str) -> Vec<(&str, bool)> {
    let mut pieces = Vec::new();
    let (mut start, mut at) = (0, 0);
    while at < text.len() {
        let rest = &text[at..];
        let line_start = at == 0 || text.as_bytes()[at - 1] == b'\n';
        let code = if line_start && let Some(length) = fenced(rest) {
            Some(length)
        } else if rest.starts_with('`') {
            let ticks = run(rest, '`');
            match inline_end(&rest[ticks..], ticks) {
                Some(end) => Some(ticks + end),
                None => {
                    at += ticks;
                    continue;
                }
            }
        } else {
            None
        };
        let Some(length) = code else {
            at += rest.chars().next().map_or(1, char::len_utf8);
            continue;
        };
        if at > start {
            pieces.push((&text[start..at], false));
        }
        pieces.push((&text[at..at + length], true));
        at += length;
        start = at;
    }
    if start < text.len() {
        pieces.push((&text[start..], false));
    }
    pieces
}

fn run(text: &str, char: char) -> usize {
    text.len() - text.trim_start_matches(char).len()
}

/// The fence that opens or closes a line, and what follows it.
fn fence(line: &str) -> Option<(char, usize, &str)> {
    let indent = run(line, ' ');
    let line = line.get(indent..).filter(|_| indent <= 3)?;
    let char = line.chars().next().filter(|c| matches!(c, '`' | '~'))?;
    let length = run(line, char);
    (length >= 3).then(|| (char, length, &line[length..]))
}

/// The length of the fenced block that starts here.
fn fenced(text: &str) -> Option<usize> {
    let mut lines = text.split_inclusive('\n');
    let opening = lines.next()?;
    let (char, length, info) = fence(opening)?;
    if char == '`' && info.contains('`') {
        return None;
    }
    let mut end = opening.len();
    for line in lines {
        end += line.len();
        let closes = fence(line).is_some_and(|(own, own_length, rest)| {
            own == char && own_length >= length && rest.trim().is_empty()
        });
        if closes {
            break;
        }
    }
    Some(end)
}

/// Where the run of `ticks` backticks that closes inline code ends.
fn inline_end(text: &str, ticks: usize) -> Option<usize> {
    let mut at = 0;
    loop {
        at += text[at..].find('`')?;
        let length = run(&text[at..], '`');
        at += length;
        if length == ticks {
            return Some(at);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn commands() -> Vec<AgentSlashCommand> {
        [("review", false), ("docs", true), ("test", true)]
            .map(|(name, skill)| AgentSlashCommand {
                name: name.to_owned(),
                description: String::new(),
                argument_hint: String::new(),
                kind: Some(if skill {
                    SlashCommandKind::Skill
                } else {
                    SlashCommandKind::Command
                }),
            })
            .into()
    }

    fn prompt(text: &str) -> Prepared {
        prepare(&ClaudePromptInput::Text(text.to_owned()), &commands())
    }

    #[test]
    fn a_leading_command_runs_and_an_unknown_one_is_text() {
        assert_eq!(prompt("/compact now"), Prepared::Compact);
        assert_eq!(
            prompt("/review the /docs"),
            Prepared::Command(json!({"name": "review", "text": "the @docs", "files": [],
                "skills": [{"id": "docs", "mention": {"start": 4, "end": 9, "text": "@docs"}}]}))
        );
        for text in ["/reviewer x", "see /tmp/docs", "/ docs"] {
            let same = json!({"text": text, "files": []});
            assert_eq!(prompt(text), Prepared::Prompt(same));
        }
    }

    #[test]
    fn skills_are_mentioned_outside_code() {
        assert_eq!(
            prompt("é😀 use /docs, not `/test` or x/test\n```\n/test\n```\n"),
            Prepared::Prompt(json!({
                "text": "é😀 use @docs, not `/test` or x/test\n```\n/test\n```\n", "files": [],
                "skills": [{"id": "docs", "mention": {"start": 8, "end": 13, "text": "@docs"}}],
            }))
        );
        let input = ClaudePromptInput::Blocks(vec![
            ClaudePromptBlock::Text("/docs /test".into()),
            ClaudePromptBlock::Attachment("notes /docs".into()),
            ClaudePromptBlock::Image {
                mime_type: "image/png".into(),
                data: "AA".into(),
            },
        ]);
        assert_eq!(
            prepare(&input, &commands()),
            Prepared::Prompt(json!({
                "text": "Use the docs, test skills.\nnotes /docs",
                "files": [{"uri": "data:image/png;base64,AA"}],
                "skills": [{"id": "docs"}, {"id": "test"}],
            }))
        );
    }
}
