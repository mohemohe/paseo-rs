//! Blocking one-shot commit generation. Keep prompts and CLI output out of logs.
use std::fmt::Write;
use std::path::Path;
use std::time::Duration;

use paseo_agent::ClaudeCliLocator;
use paseo_core::config::{ProviderOverride, read_persisted_config};
use paseo_core::workspace_provisioning::expand_tilde;
use paseo_protocol::{CheckoutDiffCompare, CheckoutDiffMode, DiffFileStatus, ParsedDiffFile};
use serde_json::Value;

use super::{diff, snapshot::GitCli};
use crate::integrations::{
    ClaudeCliCommitMessageGenerator, CommitMessageError as Error, CommitMessageGenerator,
    CommitMessageRequest,
};
use crate::services::process::run_bounded;

impl CommitMessageGenerator for ClaudeCliCommitMessageGenerator {
    fn generate(&self, request: CommitMessageRequest) -> Result<String, Error> {
        run_cli(request, ProviderOverride::default())
    }

    fn generate_in_daemon(
        &self,
        request: CommitMessageRequest,
        home: &Path,
    ) -> Result<String, Error> {
        let provider = read_persisted_config(home, true)
            .map_err(|_| Error("Cannot read Claude configuration".into()))?
            .agents
            .and_then(|a| a.providers)
            .and_then(|mut providers| providers.remove("claude"))
            .unwrap_or_default();
        run_cli(request, provider)
    }
}

fn run_cli(request: CommitMessageRequest, provider: ProviderOverride) -> Result<String, Error> {
    let command = provider.command.unwrap_or_else(|| vec!["claude".into()]);
    if command.is_empty() || command.iter().any(|arg| arg.trim().is_empty()) {
        return Err(Error("Invalid Claude command".into()));
    }
    let env = provider.env.unwrap_or_default();
    let executable = ClaudeCliLocator::with_executable(expand_tilde(&command[0]))
        .locate_with_env(&env)
        .map_err(|e| Error(e.to_string()))?;
    let mut args: Vec<_> = command[1..].iter().map(String::as_str).collect();
    args.extend([
        "--print",
        "--model",
        "haiku",
        "--tools",
        "",
        "--no-session-persistence",
        "--output-format",
        "json",
    ]);
    let mut child_env: Vec<(&str, &str)> = paseo_agent::login_shell::child_env().collect();
    child_env.extend(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let output = run_bounded(
        &executable,
        &args,
        &request.cwd,
        &child_env,
        Some(request.prompt.as_bytes()),
        Duration::from_secs(60),
    )
    .map_err(|e| Error(e.to_string()))?;
    if !output.success {
        return Err(Error(format!(
            "Claude exited with status {:?}",
            output.code
        )));
    }
    parse_result(&output.stdout)
}

fn validate(text: &str) -> Result<String, Error> {
    let text = text.trim();
    if text.contains('\0') || !(1..=72).contains(&text.chars().count()) {
        return Err(Error("Invalid commit message".into()));
    }
    Ok(text.to_owned())
}

fn parse_result(output: &str) -> Result<String, Error> {
    let invalid = || Error("Invalid Claude JSON result".into());
    let envelope: Value = serde_json::from_str(output).map_err(|_| invalid())?;
    if envelope["is_error"] == true {
        return Err(invalid());
    }
    let result = envelope["result"].as_str().ok_or_else(invalid)?.trim();
    let json = if let Some(body) = result.strip_prefix("```") {
        let body = body.strip_suffix("```").ok_or_else(invalid)?.trim();
        body.strip_prefix("json").unwrap_or(body).trim()
    } else {
        result
    };
    let value: Value = serde_json::from_str(json).map_err(|_| invalid())?;
    validate(value["message"].as_str().ok_or_else(invalid)?)
}

pub(super) fn resolve_commit_message(
    git: &GitCli,
    message: Option<&str>,
    paths: Option<&[String]>,
    generator: &dyn CommitMessageGenerator,
    home: &Path,
) -> String {
    if let Some(text) = message.map(str::trim).filter(|s| !s.is_empty()) {
        return text.to_owned();
    }
    prompt_for_checkout(git, paths)
        .and_then(|prompt| {
            generator.generate_in_daemon(
                CommitMessageRequest {
                    cwd: git.cwd().to_owned(),
                    prompt,
                },
                home,
            )
        })
        .and_then(|message| validate(&message))
        .unwrap_or_else(|error| {
            eprintln!("Commit message generation failed: {error}");
            "Update files".to_owned()
        })
}

fn prompt_for_checkout(git: &GitCli, paths: Option<&[String]>) -> Result<String, Error> {
    let mut files = diff::get_at_root(
        git,
        &CheckoutDiffCompare {
            mode: CheckoutDiffMode::Uncommitted,
            base_ref: None,
            ignore_whitespace: None,
        },
        None,
    )
    .map_err(Error)?;
    if let Some(paths) = paths {
        let selected: Vec<_> = paths
            .iter()
            .map(|path| {
                Path::new(path)
                    .components()
                    .filter(|c| !matches!(c, std::path::Component::CurDir))
                    .collect::<std::path::PathBuf>()
            })
            .collect();
        let includes = |path: &str| selected.iter().any(|p| Path::new(path).starts_with(p));
        files.retain_mut(|file| {
            // A rename can cross the selection boundary. Never send the
            // other side's path or removed content in that case.
            let current = includes(&file.path);
            if let Some(old) = &file.old_path {
                match (includes(old), current) {
                    (true, false) => {
                        file.path = file.old_path.take().unwrap();
                        file.is_deleted = true;
                        return true;
                    }
                    (false, true) => {
                        file.old_path = None;
                        file.is_new = true;
                    }
                    _ => {}
                }
            }
            current
        });
    }
    let config = std::fs::read(git.cwd().join("paseo.json"))
        .ok()
        .and_then(|data| serde_json::from_slice::<Value>(&data).ok());
    let style = config.as_ref().and_then(|v| {
        v.pointer("/metadataGeneration/commitMessage/instructions")?
            .as_str()
    });
    let patch = raw_patch(git, &files)?;
    Ok(build_prompt(style, &files, &patch))
}

// Preserve Git's mode changes, rename headers, hunk context and final-newline
// markers. Only pass literal paths from the filtered structured diff.
fn raw_patch(git: &GitCli, files: &[ParsedDiffFile]) -> Result<String, Error> {
    let failure = || Error("Cannot read commit patch".into());
    if files.is_empty() {
        return Ok(String::new());
    }
    let others = git
        .stdout(&["ls-files", "-z", "--others", "--exclude-standard"])
        .ok_or_else(failure)?;
    let untracked: std::collections::HashSet<_> = others.split_terminator('\0').collect();
    let base = git
        .stdout(&["rev-parse", "--verify", "HEAD"])
        .or_else(|| git.stdout(&["hash-object", "-t", "tree", "--stdin"]))
        .ok_or_else(failure)?;
    let flags = [
        "--literal-pathspecs",
        "diff",
        "--no-color",
        "--no-ext-diff",
        "--no-textconv",
    ];
    let mut args = flags.to_vec();
    args.extend([base.as_str(), "--"]);
    let mut patch = String::new();
    let mut new_files = Vec::new();
    for file in files {
        match file.status {
            Some(DiffFileStatus::Binary) => {
                writeln!(patch, "# {}: binary diff omitted", file.path).unwrap()
            }
            Some(DiffFileStatus::TooLarge) => {
                writeln!(patch, "# {}: diff too large omitted", file.path).unwrap()
            }
            _ if untracked.contains(file.path.as_str()) => new_files.push(file.path.as_str()),
            _ => {
                if let Some(old) = &file.old_path {
                    args.push(old);
                }
                args.push(&file.path);
            }
        }
    }
    if args.len() > flags.len() + 2 {
        let output = git.run(&args).filter(|o| o.success).ok_or_else(failure)?;
        patch.push_str(&output.stdout);
    }
    for path in new_files {
        if patch.len() > 120_000 && patch.chars().nth(120_000).is_some() {
            break;
        }
        let mut args = flags.to_vec();
        args.extend(["--no-index", "--", "/dev/null", path]);
        let output = git
            .run(&args)
            .filter(|o| matches!(o.code, Some(0 | 1)))
            .ok_or_else(failure)?;
        patch.push_str(&output.stdout);
    }
    Ok(patch)
}

fn build_prompt(style: Option<&str>, files: &[ParsedDiffFile], patch: &str) -> String {
    let style = style
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Concise, imperative mood, no trailing period.");
    let mut prompt = format!(
        "Write a concise git commit message for the changes below.\n\n{style}\n\nReturn JSON only with a single field 'message'.\n\nFiles changed:"
    );
    if files.is_empty() {
        prompt.push_str(" (unknown)");
    }
    for file in files {
        let kind = if file.is_new {
            "A"
        } else if file.is_deleted {
            "D"
        } else {
            "M"
        };
        let status = match file.status {
            Some(DiffFileStatus::Binary) => " [binary]",
            Some(DiffFileStatus::TooLarge) => " [too_large]",
            _ => "",
        };
        write!(
            prompt,
            "\n{kind}\t{}\t(+{} -{}){status}",
            file.path, file.additions, file.deletions
        )
        .unwrap();
    }
    prompt.push_str("\n\n");
    if patch.is_empty() {
        prompt.push_str("(No diff available)");
    } else if let Some((end, _)) = patch.char_indices().nth(120_000) {
        prompt.push_str(&patch[..end]);
        prompt.push_str("\n\n... (diff truncated to 120000 chars)\n");
    } else {
        prompt.push_str(patch);
    }
    prompt
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompt_defaults_and_unicode_limit() {
        assert_eq!(
            build_prompt(None, &[], ""),
            "Write a concise git commit message for the changes below.\n\nConcise, imperative mood, no trailing period.\n\nReturn JSON only with a single field 'message'.\n\nFiles changed: (unknown)\n\n(No diff available)"
        );
        let prompt = build_prompt(Some(" Be brief "), &[], &"字".repeat(120001));
        assert!(prompt.contains("\n\nBe brief\n\n"));
        assert_eq!(prompt.matches('字').count(), 120000);
        assert!(prompt.ends_with("\n\n... (diff truncated to 120000 chars)\n"));
    }

    #[test]
    fn validates_claude_result() {
        let parse = |result: &str| parse_result(&serde_json::json!({"result":result}).to_string());
        assert_eq!(
            parse("```json\n{\"message\":\" Add widget \"}\n```").unwrap(),
            "Add widget"
        );
        assert!(parse("not json").is_err());
        assert!(parse(r#"{"message":" "}"#).is_err());
        assert!(parse_result(r#"{"is_error":true,"result":"{}"}"#).is_err());
        assert!(validate(&"字".repeat(73)).is_err());
        assert!(validate(&format!("{}\n\nBody", "字".repeat(66))).is_ok());
        assert!(validate(&format!("{}\n\nBody", "字".repeat(67))).is_err());
    }
}
