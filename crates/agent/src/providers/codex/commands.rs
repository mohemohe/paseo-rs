//! The skills and slash commands of Codex (upstream `codex/skill-mentions.ts` and `listCommands`
//! in `codex-app-server-agent.ts`).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use paseo_protocol::{AgentSlashCommand, SlashCommandKind};
use serde_json::{Value, json};

use super::super::common::extract_prompt_parts;
use crate::prompt::{ClaudePromptBlock, ClaudePromptInput};

/// Codex takes `--enable goals` from this version on.
const GOALS_SINCE: [u32; 3] = [0, 128, 0];
const PROMPTS: &str = "prompts:";
/// Punctuation that ends a sentence, not the name of a skill.
const TRAILING: &[char] = &['.', ',', '!', '?', ';', ':', ')', ']', '}'];

#[derive(Clone, Debug, PartialEq)]
pub(super) struct Skill {
    name: String,
    description: String,
    path: String,
}

#[derive(Clone, Debug, PartialEq)]
pub(super) enum Goal {
    Usage,
    Set(String),
    Pause,
    Resume,
    Clear,
}

/// The first `major.minor.patch` in the text.
pub(super) fn version(text: &str) -> Option<[u32; 3]> {
    text.split(|c: char| !c.is_ascii_digit() && c != '.')
        .find_map(|word| {
            let mut parts = word.split('.').map(|part| part.parse().ok());
            Some([parts.next()??, parts.next()??, parts.next()??])
        })
}

pub(super) fn has_goals(version_output: &str) -> bool {
    version(version_output).is_some_and(|version| version >= GOALS_SINCE)
}

/// The enabled skills in the answer to `skills/list`.
pub(super) fn skills(answer: &Value) -> Vec<Skill> {
    let entries = answer["data"].as_array().into_iter().flatten();
    let mut skills: Vec<Skill> = Vec::new();
    for skill in entries.flat_map(|entry| entry["skills"].as_array().into_iter().flatten()) {
        let (Some(name), Some(path)) = (skill["name"].as_str(), skill["path"].as_str()) else {
            continue;
        };
        if skill["enabled"] == false || skills.iter().any(|own| own.name == name) {
            continue;
        }
        let description = skill["description"]
            .as_str()
            .or_else(|| skill["shortDescription"].as_str());
        skills.push(Skill {
            name: name.to_owned(),
            description: description.unwrap_or("Skill").to_owned(),
            path: path.to_owned(),
        });
    }
    skills
}

/// The skills in the directories where Codex looks for them (upstream `listCodexSkills`).
pub(super) fn scan_skills(cwd: &Path, home: Option<&Path>) -> Vec<Skill> {
    let own = |dir: &Path| dir.join(".codex").join("skills");
    let mut places = vec![own(cwd)];
    if let Some(root) = cwd.ancestors().find(|dir| dir.join(".git").exists()) {
        places.extend(cwd.parent().map(own));
        places.push(own(root));
    }
    places.extend(home.map(|home| home.join("skills")));
    let mut skills: Vec<Skill> = Vec::new();
    for entry in places
        .iter()
        .filter_map(|dir| std::fs::read_dir(dir).ok())
        .flat_map(|entries| entries.flatten())
    {
        let file = entry.path().join("SKILL.md");
        let Ok(content) = std::fs::read_to_string(&file) else {
            continue;
        };
        let (mut meta, _) = front_matter(&content);
        let (Some(name), Some(description)) = (meta.remove("name"), meta.remove("description"))
        else {
            continue;
        };
        if skills.iter().all(|own| own.name != name) {
            skills.push(Skill {
                name,
                description,
                path: file.to_string_lossy().into_owned(),
            });
        }
    }
    skills
}

/// Every command but the custom prompts.
pub(super) fn list(skills: &[Skill], goals: bool) -> Vec<AgentSlashCommand> {
    let command = |name: &str, description: &str, hint: &str, kind| AgentSlashCommand {
        name: name.to_owned(),
        description: description.to_owned(),
        argument_hint: hint.to_owned(),
        kind: Some(kind),
    };
    let mut commands = vec![command(
        "compact",
        "Summarize conversation to prevent hitting the context limit",
        "",
        SlashCommandKind::Command,
    )];
    commands.extend(
        skills
            .iter()
            .map(|skill| command(&skill.name, &skill.description, "", SlashCommandKind::Skill)),
    );
    if goals {
        commands.push(command(
            "goal",
            "Set, pause, resume, or clear the agent's goal",
            "[<objective>|pause|resume|clear]",
            SlashCommandKind::Command,
        ));
    }
    commands
}

/// Replaces the custom prompts in a list of commands with those there are now, and sorts it.
pub(super) fn read_prompts(commands: &mut Vec<AgentSlashCommand>, home: Option<&Path>) {
    commands.retain(|command| !command.name.starts_with(PROMPTS));
    commands.extend(home.map(custom_prompts).unwrap_or_default());
    commands.sort_by(|a, b| a.name.cmp(&b.name));
}

/// The prompts the user keeps in `$CODEX_HOME/prompts`.
fn custom_prompts(home: &Path) -> Vec<AgentSlashCommand> {
    let entries = std::fs::read_dir(home.join("prompts"));
    entries
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let file = entry.file_name().into_string().ok()?;
            let name = file.strip_suffix(".md").filter(|name| !name.is_empty())?;
            if !entry.file_type().ok()?.is_file() {
                return None;
            }
            let content = std::fs::read_to_string(entry.path()).ok()?;
            let (mut meta, _) = front_matter(&content);
            let hint = meta
                .remove("argument-hint")
                .or_else(|| meta.remove("argument_hint"));
            Some(AgentSlashCommand {
                name: format!("{PROMPTS}{name}"),
                description: meta
                    .remove("description")
                    .unwrap_or_else(|| "Custom prompt".to_owned()),
                argument_hint: hint.unwrap_or_default(),
                kind: Some(SlashCommandKind::Command),
            })
        })
        .collect()
}

/// The `key: value` lines between the `---` lines at the start, and the text after them.
fn front_matter(markdown: &str) -> (BTreeMap<String, String>, String) {
    let lines: Vec<&str> = markdown.split('\n').collect();
    let end = lines.iter().skip(1).position(|line| line.trim() == "---");
    let (Some(end), "---") = (end, lines[0].trim()) else {
        return (BTreeMap::new(), markdown.to_owned());
    };
    let meta = lines[1..=end]
        .iter()
        .filter_map(|line| {
            let (key, value) = line.trim().split_once(':')?;
            let (key, value) = (key.trim(), value.trim());
            let value = value.strip_prefix(['\'', '"']).unwrap_or(value);
            let value = value.strip_suffix(['\'', '"']).unwrap_or(value);
            (!key.is_empty() && !key.starts_with('#') && !value.is_empty())
                .then(|| (key.to_owned(), value.to_owned()))
        })
        .collect();
    (meta, lines[end + 2..].join("\n"))
}

/// The command that a prompt without attachments starts with, and its arguments.
pub(super) fn command(input: &ClaudePromptInput) -> Option<(&str, &str)> {
    let ClaudePromptInput::Text(text) = input else {
        return None;
    };
    split_command(text)
}

/// `/compact` or `/goal`, which Paseo runs itself. Another agent's message names its sender at
/// the end, which is no argument.
pub(super) fn own_command(input: &ClaudePromptInput) -> Option<(&str, &str)> {
    let ClaudePromptInput::Text(text) = input else {
        return None;
    };
    let text = match text.rsplit_once("\n\n<paseo-message ") {
        Some((body, marker)) if marker.trim_end().ends_with("/>") => body,
        _ => text,
    };
    split_command(text).filter(|(name, _)| matches!(*name, "compact" | "goal"))
}

fn split_command(text: &str) -> Option<(&str, &str)> {
    let rest = text.trim().strip_prefix('/')?;
    let end = rest.find(char::is_whitespace).unwrap_or(rest.len());
    let (name, args) = rest.split_at(end);
    (!name.is_empty() && !name.contains('/')).then(|| (name, args.trim()))
}

pub(super) fn goal(args: &str) -> Goal {
    match args.to_lowercase().as_str() {
        "" => Goal::Usage,
        "pause" => Goal::Pause,
        "resume" => Goal::Resume,
        "clear" => Goal::Clear,
        _ => Goal::Set(args.to_owned()),
    }
}

/// The file of the custom prompt that a command names.
pub(super) fn prompt_file(home: &Path, name: &str) -> Option<PathBuf> {
    let name = name.strip_prefix(PROMPTS)?;
    let file = home.join("prompts").join(format!("{name}.md"));
    (!name.is_empty() && !name.contains('\\') && file.is_file()).then_some(file)
}

/// Whether the text could name a skill, so that their list matters.
pub(super) fn may_name_skill(input: &ClaudePromptInput) -> bool {
    let named = |text: &str| {
        text.split_whitespace()
            .any(|token| skill_name(token).is_some())
    };
    match input {
        ClaudePromptInput::Text(text) => named(text),
        ClaudePromptInput::Blocks(blocks) => blocks
            .iter()
            .any(|block| matches!(block, ClaudePromptBlock::Text(text) if named(text))),
    }
}

fn skill_name(token: &str) -> Option<&str> {
    let name = token.strip_prefix('/')?.trim_end_matches(TRAILING);
    (!name.is_empty() && !name.contains(['/', '"', '\''])).then_some(name)
}

/// The text with each `/skill` as `$skill`, as Codex reads it. Adds the skills to `found`.
fn rewrite<'a>(text: &str, skills: &'a [Skill], found: &mut Vec<&'a Skill>) -> String {
    let mut out = String::with_capacity(text.len());
    for word in text.split_inclusive(char::is_whitespace) {
        let named = skill_name(word.trim_end_matches(char::is_whitespace))
            .and_then(|name| skills.iter().find(|skill| skill.name == name));
        if let Some(skill) = named {
            if !found.contains(&skill) {
                found.push(skill);
            }
            out.push('$');
            out.push_str(&word[1..]);
        } else {
            out.push_str(word);
        }
    }
    out
}

/// What Codex takes for the prompt, and whether it names a skill.
pub(super) fn input_items(input: &ClaudePromptInput, skills: &[Skill]) -> (Vec<Value>, bool) {
    let mut found = Vec::new();
    let input = match input {
        ClaudePromptInput::Text(text) => ClaudePromptInput::Text(rewrite(text, skills, &mut found)),
        ClaudePromptInput::Blocks(blocks) => ClaudePromptInput::Blocks(
            blocks
                .iter()
                .map(|block| match block {
                    ClaudePromptBlock::Text(text) => {
                        ClaudePromptBlock::Text(rewrite(text, skills, &mut found))
                    }
                    other => other.clone(),
                })
                .collect(),
        ),
    };
    let mut items = skill_items(&found);
    let (text, images) = extract_prompt_parts(&input);
    if !text.is_empty() {
        items.push(json!({ "type": "text", "text": text }));
    }
    for (mime_type, data) in images {
        items.push(json!({
            "type": "image",
            "url": format!("data:{mime_type};base64,{data}"),
        }));
    }
    (items, !found.is_empty())
}

fn skill_items(skills: &[&Skill]) -> Vec<Value> {
    let items = skills
        .iter()
        .map(|skill| json!({ "type": "skill", "name": skill.name, "path": skill.path }));
    items.collect()
}

/// What Codex takes for a custom prompt.
pub(super) fn custom_prompt_items(markdown: &str, args: &str, skills: &[Skill]) -> Vec<Value> {
    let mut found = Vec::new();
    let args = rewrite(args, skills, &mut found);
    let mut items = skill_items(&found);
    let (_, body) = front_matter(markdown);
    items.push(json!({ "type": "text", "text": expand(&body, &args) }));
    items
}

/// Fills in `$1` to `$9`, `$ARGUMENTS` and the names given as `name=value`. Inserted text is not
/// expanded again.
fn expand(template: &str, args: &str) -> String {
    let (mut named, mut positional) = (Vec::new(), Vec::new());
    for token in tokens(args) {
        match token.split_once('=') {
            Some((key, value)) if !key.is_empty() => {
                named.retain(|(own, _): &(String, String)| own != key);
                named.push((key.to_owned(), value.to_owned()));
            }
            _ => positional.push(token),
        }
    }
    named.sort_by_key(|(key, _)| std::cmp::Reverse(key.len()));
    let mut out = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(at) = rest.find('$') {
        out.push_str(&rest[..at]);
        rest = &rest[at + 1..];
        let digit = rest.chars().next().and_then(|c| c.to_digit(10));
        if let Some(after) = rest.strip_prefix('$') {
            out.push('$');
            rest = after;
        } else if let Some(after) = rest.strip_prefix("ARGUMENTS") {
            out.push_str(args);
            rest = after;
        } else if let Some(digit @ 1..) = digit {
            let value = positional.get(digit as usize - 1);
            out.push_str(value.map_or("", String::as_str));
            rest = &rest[1..];
        } else if let Some((value, after)) = named.iter().find_map(|(key, value)| {
            let after = rest.strip_prefix(key.as_str())?;
            let ends = !after.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_');
            ends.then_some((value, after))
        }) {
            out.push_str(value);
            rest = after;
        } else {
            out.push('$');
        }
    }
    out.push_str(rest);
    out
}

/// The words of the arguments. Quotes keep words together.
fn tokens(args: &str) -> Vec<String> {
    let (mut tokens, mut current) = (Vec::new(), String::new());
    let mut quote = None;
    let mut chars = args.chars().peekable();
    while let Some(c) = chars.next() {
        match quote {
            Some(open) if c == open => quote = None,
            Some(open) => {
                let escaped = chars.next_if(|&next| {
                    c == '\\' && (next == open || matches!(next, '\\' | 'n' | 't'))
                });
                current.push(match escaped {
                    Some('n') => '\n',
                    Some('t') => '\t',
                    Some(other) => other,
                    None => c,
                });
            }
            None if matches!(c, '\'' | '"') => quote = Some(c),
            None if c.is_whitespace() => {
                if !current.is_empty() {
                    tokens.push(std::mem::take(&mut current));
                }
            }
            None => current.push(c),
        }
    }
    if !current.is_empty() {
        tokens.push(current);
    }
    tokens
}

#[cfg(test)]
mod tests {
    use super::*;

    fn docs() -> Vec<Skill> {
        skills(&json!({"data": [{"skills": [
            {"name": "docs", "path": "/s/docs", "shortDescription": "Docs"},
            {"name": "docs", "path": "/other"},
            {"name": "off", "path": "/s/off", "enabled": false},
        ]}]}))
    }

    #[test]
    fn a_named_skill_goes_along_with_the_prompt() {
        let skills = docs();
        assert_eq!(skills.len(), 1);
        let input = ClaudePromptInput::Text("Read (/docs) /docs, /docs/api.md\n/off".to_owned());
        assert!(may_name_skill(&input));
        assert_eq!(
            input_items(&input, &skills),
            (
                vec![
                    json!({"type": "skill", "name": "docs", "path": "/s/docs"}),
                    json!({"type": "text", "text": "Read (/docs) $docs, /docs/api.md\n/off"}),
                ],
                true
            )
        );
        let path = ClaudePromptInput::Text("see /tmp/a".to_owned());
        assert!(!may_name_skill(&path));
    }

    #[test]
    fn a_custom_prompt_takes_its_arguments() {
        let markdown =
            "---\ndescription: \"Fix\"\n# no: comment\n---\n$1 of $NAME ($ARGUMENTS) $$1 $2 $NAMES";
        let (meta, _) = front_matter(markdown);
        assert_eq!(meta, BTreeMap::from([("description".into(), "Fix".into())]));
        let args = r#"'a $1' NAME="b \"c\"""#;
        assert_eq!(
            custom_prompt_items(markdown, args, &docs()),
            [json!({"type": "text", "text": format!("a $1 of b \"c\" ({args}) $1  $NAMES")})]
        );
        assert_eq!(front_matter("---\nopen").1, "---\nopen");
    }

    #[test]
    fn commands_are_read_from_the_start_of_the_text() {
        let text = |text: &str| ClaudePromptInput::Text(text.to_owned());
        let input = text(" /goal ship it ");
        assert_eq!(command(&input), Some(("goal", "ship it")));
        let sent = text("/goal pause\n\n<paseo-message kind=\"agent-message\" length=\"11\"/>");
        assert_eq!(own_command(&sent), Some(("goal", "pause")));
        assert_eq!(own_command(&text("/other")), None);
        assert_eq!(goal("ship it"), Goal::Set("ship it".to_owned()));
        assert_eq!(goal("PAUSE"), Goal::Pause);
        for plain in ["/tmp/a", "/ x", "say /goal"] {
            assert_eq!(command(&text(plain)), None, "{plain}");
        }
        assert!(has_goals("codex-cli 0.128.0"));
        assert!(!has_goals("codex-cli 0.127.9"));
        assert!(!has_goals(""));
    }
}
