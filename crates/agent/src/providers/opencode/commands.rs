//! The slash commands of OpenCode 1 (upstream `listOpenCodeCommandsFromSdk` and
//! `resolveSlashCommandInvocation`).

use paseo_protocol::{AgentSlashCommand, SlashCommandKind};

use super::{HTTP_TIMEOUT, HttpTarget, url_encode};
use crate::prompt::{ClaudePromptBlock, ClaudePromptInput};

/// The commands that Paseo turns into a call of their own.
pub(super) fn builtin() -> Vec<AgentSlashCommand> {
    ["compact", "summarize"]
        .map(|name| AgentSlashCommand {
            name: name.to_owned(),
            description: "Compact the current session".to_owned(),
            argument_hint: String::new(),
            kind: Some(SlashCommandKind::Command),
        })
        .into()
}

pub(super) async fn list(target: &HttpTarget, cwd: &str) -> Result<Vec<AgentSlashCommand>, String> {
    let path = format!("/command?directory={}", url_encode(cwd));
    let listed = target.request_json("GET", &path, None, HTTP_TIMEOUT);
    let listed = listed.await?;
    let rows = listed
        .as_array()
        .ok_or("OpenCode did not list its commands")?;
    let mut commands = builtin();
    for row in rows {
        let Some(name) = row["name"].as_str() else {
            continue;
        };
        let hints = row["hints"].as_array().into_iter().flatten();
        let hints: Vec<&str> = hints.filter_map(|hint| hint.as_str()).collect();
        let command = AgentSlashCommand {
            name: name.to_owned(),
            description: row["description"].as_str().unwrap_or_default().to_owned(),
            argument_hint: hints.join(" "),
            kind: Some(if row["source"] == "skill" {
                SlashCommandKind::Skill
            } else {
                SlashCommandKind::Command
            }),
        };
        match commands.iter_mut().find(|own| own.name == name) {
            Some(own) => *own = command,
            None => commands.push(command),
        }
    }
    Ok(commands)
}

/// The name and the arguments, when the whole prompt can be a command.
pub(super) fn parse(input: &ClaudePromptInput) -> Option<(&str, &str)> {
    let text = match input {
        ClaudePromptInput::Text(text) => text,
        ClaudePromptInput::Blocks(blocks) => match blocks.as_slice() {
            [ClaudePromptBlock::Text(text)] => text,
            _ => return None,
        },
    };
    let text = text.trim().strip_prefix('/')?;
    let (name, args) = text.split_once(char::is_whitespace).unwrap_or((text, ""));
    (!name.is_empty() && !name.contains('/')).then(|| (name, args.trim()))
}
