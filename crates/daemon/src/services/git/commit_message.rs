//! Blocking one-shot commit generation. Keep prompts and CLI output out of logs.
use std::fmt::Write;
use std::path::Path;
use std::time::{Duration, Instant};

use paseo_agent::{
    ClaudeCliLocator, ClaudeModelSettings, ClaudeSessionOptions, ClaudeThinkingConfig,
    merge_command_settings, normalize_generation_thinking_option_id,
};
use paseo_core::config::{ProviderOverride, read_persisted_config};
use paseo_core::workspace_provisioning::expand_tilde;
use paseo_protocol::{CheckoutDiffCompare, CheckoutDiffMode, DiffFileStatus, ParsedDiffFile};
use serde_json::Value;

use super::{diff, snapshot::GitCli};
use crate::integrations::{
    ClaudeCliCommitMessageGenerator, CommitMessageError as Error, CommitMessageGenerator,
    CommitMessageRequest, GenerationSelection,
};
use crate::services::process::run_bounded;
use crate::services::structured_generation::resolve_generation_candidates;

const CLI_TIMEOUT: Duration = Duration::from_secs(60);
const GENERATION_TIMEOUT: Duration = Duration::from_secs(300);

impl CommitMessageGenerator for ClaudeCliCommitMessageGenerator {
    fn generate(&self, request: CommitMessageRequest) -> Result<String, Error> {
        run_cli(
            &request,
            &ProviderOverride::default(),
            None,
            None,
            CLI_TIMEOUT,
        )
    }

    fn generate_in_daemon(
        &self,
        request: CommitMessageRequest,
        home: &Path,
    ) -> Result<String, Error> {
        let agents = read_persisted_config(home, true)
            .map_err(|_| Error("Cannot read Claude configuration".into()))?
            .agents
            .unwrap_or_default();
        let provider = agents
            .providers
            .as_ref()
            .and_then(|providers| providers.get("claude"))
            .cloned()
            .unwrap_or_default();
        let models = crate::services::agent::catalog::standalone_generation_models(&provider);
        let selection = request
            .selection
            .as_ref()
            .and_then(GenerationSelection::candidate);
        let candidates = resolve_generation_candidates(&agents, &models, selection.as_ref());
        if candidates.is_empty() {
            return Err(Error(
                "No structured generation candidates available".into(),
            ));
        }
        // One shared deadline across the whole fallback waterfall.
        let deadline = Instant::now() + GENERATION_TIMEOUT;
        let mut last_error = None;
        for candidate in candidates {
            let Some(timeout) = attempt_timeout(deadline, Instant::now()) else {
                break;
            };
            match run_cli(
                &request,
                &provider,
                candidate.model.as_deref(),
                candidate.thinking_option_id.as_deref(),
                timeout,
            ) {
                Ok(message) => return Ok(message),
                Err(error) => last_error = Some(error),
            }
        }
        Err(last_error.unwrap_or_else(|| Error("Structured generation timed out".into())))
    }
}

/// Each attempt may use the whole remaining shared deadline (upstream passes
/// the remaining agent-response-loop timeout straight to the CLI).
fn attempt_timeout(deadline: Instant, now: Instant) -> Option<Duration> {
    let remaining = deadline.saturating_duration_since(now);
    (!remaining.is_zero()).then_some(remaining)
}

fn run_cli(
    request: &CommitMessageRequest,
    provider: &ProviderOverride,
    model: Option<&str>,
    thinking_option_id: Option<&str>,
    timeout: Duration,
) -> Result<String, Error> {
    let command = provider
        .command
        .clone()
        .unwrap_or_else(|| vec!["claude".into()]);
    if command.is_empty() || command.iter().any(|arg| arg.trim().is_empty()) {
        return Err(Error("Invalid Claude command".into()));
    }
    let env = provider.env.clone().unwrap_or_default();
    let executable = ClaudeCliLocator::with_executable(expand_tilde(&command[0]))
        .locate_with_env(&env)
        .map_err(|e| Error(e.to_string()))?;
    let args = cli_args(&request.cwd, &command[1..], model, thinking_option_id)?;
    let mut child_env: Vec<(&str, &str)> = paseo_agent::login_shell::child_env().collect();
    child_env.extend(env.iter().map(|(k, v)| (k.as_str(), v.as_str())));
    let output = run_bounded(
        &executable,
        &args,
        &request.cwd,
        &child_env,
        Some(request.prompt.as_bytes()),
        timeout,
    )
    .map_err(|e| Error(e.to_string()))?;
    if !output.success {
        return Err(Error(format!(
            "Claude exited with status {:?}",
            output.code
        )));
    }
    // The generator trait returns one string. Preserve the structured PR
    // result for the caller instead of applying commit-message validation.
    if request.prompt.starts_with(PR_CONTRACT) {
        let invalid = || Error("Invalid Claude PR result".into());
        let envelope: Value = serde_json::from_str(&output.stdout).map_err(|_| invalid())?;
        if envelope["is_error"] == true {
            return Err(invalid());
        }
        let result = envelope["result"].as_str().ok_or_else(invalid)?;
        // Treat an unparseable PR payload as a failed candidate so the
        // fallback waterfall can try the next one.
        parse_pr_text(result).ok_or_else(invalid)?;
        return Ok(result.to_owned());
    }
    parse_result(&output.stdout)
}

/// One-shot CLI arguments with the same model/thinking conversion as
/// `ClaudeModelSettings::apply_to_launch` (the interactive launch path).
fn cli_args(
    cwd: &Path,
    command_args: &[String],
    model: Option<&str>,
    thinking_option_id: Option<&str>,
) -> Result<Vec<String>, Error> {
    let mut options = ClaudeSessionOptions::default();
    ClaudeModelSettings {
        model: Some(model.unwrap_or("haiku").to_owned()),
        thinking_option_id: normalize_generation_thinking_option_id(thinking_option_id)
            .map(str::to_owned),
        ..Default::default()
    }
    .apply_to_launch(&mut options)
    .map_err(|error| Error(error.to_string()))?;
    let mut args = command_args.to_vec();
    args.push("--print".into());
    if let Some(model) = &options.model {
        args.push("--model".into());
        args.push(model.clone());
    }
    match options.thinking {
        Some(ClaudeThinkingConfig::Adaptive { display }) => {
            args.push("--thinking=adaptive".into());
            if let Some(display) = display {
                args.push(format!("--thinking-display={}", display.as_str()));
            }
        }
        Some(ClaudeThinkingConfig::Disabled) => args.push("--thinking=disabled".into()),
        None => {}
    }
    if let Some(effort) = options.effort {
        args.push(format!("--effort={}", effort.as_str()));
    }
    args.extend(
        [
            "--tools",
            "",
            "--no-session-persistence",
            "--output-format",
            "json",
        ]
        .map(String::from),
    );
    merge_command_settings(&args, cwd, &options.settings).map_err(|error| Error(error.to_string()))
}

const PR_CONTRACT: &str = "Write a pull request title and body for the changes below.";

pub(super) fn resolve_pr_text(
    git: &GitCli,
    title: Option<&str>,
    body: Option<&str>,
    base_ref: Option<&str>,
    generator: &dyn CommitMessageGenerator,
    home: &Path,
    selection: Option<&GenerationSelection>,
) -> (String, String) {
    let title = title.map(str::trim).filter(|s| !s.is_empty());
    let body = body.map(str::trim).filter(|s| !s.is_empty());
    if let (Some(title), Some(body)) = (title, body) {
        return (title.to_owned(), body.to_owned());
    }
    let (generated_title, generated_body) =
        pr_prompt(git, base_ref, host_instructions(home).as_deref())
            .and_then(|prompt| {
                generator
                    .generate_in_daemon(
                        CommitMessageRequest {
                            cwd: git.cwd().to_owned(),
                            prompt,
                            selection: selection.cloned(),
                        },
                        home,
                    )
                    .ok()
            })
            .and_then(|text| parse_pr_text(&text))
            .unwrap_or_else(|| {
                (
                    "Update changes".into(),
                    "Automated PR generated by Paseo.".into(),
                )
            });
    (
        title.map(str::to_owned).unwrap_or(generated_title),
        body.map(str::to_owned).unwrap_or(generated_body),
    )
}

fn parse_pr_text(text: &str) -> Option<(String, String)> {
    let text = text.trim();
    let json = if let Some(inner) = text.strip_prefix("```") {
        let inner = inner.strip_suffix("```")?.trim();
        inner.strip_prefix("json").unwrap_or(inner)
    } else {
        text
    };
    let value: Value = serde_json::from_str(json).ok()?;
    let title = validate(value["title"].as_str()?).ok()?;
    let body = value["body"].as_str()?.trim();
    (!body.is_empty() && !body.contains('\0')).then(|| (title, body.to_owned()))
}

fn host_instructions(home: &Path) -> Option<String> {
    read_persisted_config(home, true)
        .ok()?
        .agents?
        .metadata_generation?
        .instructions
        .map(|instructions| instructions.trim().to_owned())
        .filter(|instructions| !instructions.is_empty())
}

fn host_block(host_instructions: Option<&str>, has_project_override: bool) -> Option<String> {
    let host = host_instructions?.trim();
    if host.is_empty() {
        return None;
    }
    let label = if has_project_override {
        "Additional host instructions (follow these too, unless the style above says otherwise)"
    } else {
        "Additional instructions"
    };
    Some(format!("{label}:\n{host}"))
}

fn pr_prompt(
    git: &GitCli,
    base_ref: Option<&str>,
    host_instructions: Option<&str>,
) -> Option<String> {
    use paseo_protocol::DiffLineType;

    const MAX_PATCH_CHARS: usize = 200_000;
    let files = diff::get_at_root(
        git,
        &CheckoutDiffCompare {
            mode: CheckoutDiffMode::Base,
            base_ref: base_ref.map(str::to_owned),
            ignore_whitespace: None,
        },
        None,
    )
    .ok()?;
    let config = project_config(git);
    let override_style = config
        .as_ref()
        .and_then(|v| {
            v.pointer("/metadataGeneration/pullRequest/instructions")?
                .as_str()
        })
        .map(str::trim)
        .filter(|s| !s.is_empty());
    let style =
        override_style.unwrap_or("Clear, descriptive title; body explaining what changed and why.");
    let mut prompt = format!("{PR_CONTRACT}\n\n{style}");
    if let Some(block) = host_block(host_instructions, override_style.is_some()) {
        prompt.push_str("\n\n");
        prompt.push_str(&block);
    }
    prompt.push_str("\n\nReturn JSON only with fields 'title' and 'body'.\n\nFiles changed:");
    let mut patch = String::new();
    for file in files {
        let kind = if file.is_new {
            "A"
        } else if file.is_deleted {
            "D"
        } else {
            "M"
        };
        write!(
            prompt,
            "\n{kind}\t{}\t(+{} -{})",
            file.path, file.additions, file.deletions
        )
        .unwrap();
        // Four UTF-8 bytes per character at most. Keep listing all files.
        if patch.len() > MAX_PATCH_CHARS * 4 {
            continue;
        }
        writeln!(
            patch,
            "diff --git a/{} b/{}",
            file.old_path.as_ref().unwrap_or(&file.path),
            file.path
        )
        .unwrap();
        for line in file.hunks.iter().flat_map(|h| &h.lines) {
            let prefix = match line.r#type {
                DiffLineType::Header => "",
                DiffLineType::Add => "+",
                DiffLineType::Remove => "-",
                DiffLineType::Context => " ",
            };
            writeln!(patch, "{prefix}{}", line.content).unwrap();
        }
    }
    prompt.push_str("\n\n");
    if patch.is_empty() {
        prompt.push_str("(No diff available)");
    } else if let Some((end, _)) = patch.char_indices().nth(MAX_PATCH_CHARS) {
        prompt.push_str(&patch[..end]);
        prompt.push_str("\n\n... (diff truncated to 200000 chars)\n");
    } else {
        prompt.push_str(&patch);
    }
    Some(prompt)
}

/// Upstream reads `paseo.json` from the repository root (`resolveRepoRoot`),
/// so a cwd inside a subdirectory still sees the project's instructions.
fn project_config(git: &GitCli) -> Option<Value> {
    let root = git
        .stdout(&["rev-parse", "--show-toplevel"])
        .map(std::path::PathBuf::from)
        .filter(|root| !root.as_os_str().is_empty())
        .unwrap_or_else(|| git.cwd().to_path_buf());
    let data = std::fs::read(root.join("paseo.json")).ok()?;
    serde_json::from_slice(&data).ok()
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
    selection: Option<GenerationSelection>,
) -> String {
    if let Some(text) = message.map(str::trim).filter(|s| !s.is_empty()) {
        return text.to_owned();
    }
    prompt_for_checkout(git, paths, host_instructions(home).as_deref())
        .and_then(|prompt| {
            generator.generate_in_daemon(
                CommitMessageRequest {
                    cwd: git.cwd().to_owned(),
                    prompt,
                    selection: selection.clone(),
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

fn prompt_for_checkout(
    git: &GitCli,
    paths: Option<&[String]>,
    host_instructions: Option<&str>,
) -> Result<String, Error> {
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
    let config = project_config(git);
    let style = config.as_ref().and_then(|v| {
        v.pointer("/metadataGeneration/commitMessage/instructions")?
            .as_str()
    });
    let patch = raw_patch(git, &files)?;
    Ok(build_prompt(style, host_instructions, &files, &patch))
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

fn build_prompt(
    style: Option<&str>,
    host_instructions: Option<&str>,
    files: &[ParsedDiffFile],
    patch: &str,
) -> String {
    let override_style = style.map(str::trim).filter(|s| !s.is_empty());
    let style = override_style.unwrap_or("Concise, imperative mood, no trailing period.");
    let mut prompt =
        format!("Write a concise git commit message for the changes below.\n\n{style}");
    if let Some(block) = host_block(host_instructions, override_style.is_some()) {
        prompt.push_str("\n\n");
        prompt.push_str(&block);
    }
    prompt.push_str("\n\nReturn JSON only with a single field 'message'.\n\nFiles changed:");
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
    fn pr_text_fills_only_missing_fields() {
        struct Generate;
        impl CommitMessageGenerator for Generate {
            fn generate(&self, request: CommitMessageRequest) -> Result<String, Error> {
                assert!(request.prompt.starts_with(PR_CONTRACT));
                Ok(r#"{"title":"Generated","body":"Generated description"}"#.into())
            }
        }
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        assert_eq!(
            resolve_pr_text(
                &git,
                Some(" Title "),
                Some(" "),
                None,
                &Generate,
                dir.path(),
                None
            ),
            ("Title".into(), "Generated description".into())
        );
        assert_eq!(
            resolve_pr_text(
                &git,
                None,
                Some(" Body "),
                None,
                &crate::integrations::OfflineCommitMessageGenerator,
                dir.path(),
                None,
            ),
            ("Update changes".into(), "Body".into())
        );
        assert!(parse_pr_text(r#"{"title":"Bad","body":" "}"#).is_none());
    }

    #[test]
    fn prompt_defaults_and_unicode_limit() {
        assert_eq!(
            build_prompt(None, None, &[], ""),
            "Write a concise git commit message for the changes below.\n\nConcise, imperative mood, no trailing period.\n\nReturn JSON only with a single field 'message'.\n\nFiles changed: (unknown)\n\n(No diff available)"
        );
        let prompt = build_prompt(Some(" Be brief "), None, &[], &"字".repeat(120001));
        assert!(prompt.contains("\n\nBe brief\n\n"));
        assert_eq!(prompt.matches('字').count(), 120000);
        assert!(prompt.ends_with("\n\n... (diff truncated to 120000 chars)\n"));
    }

    #[test]
    fn commit_prompt_places_host_instructions_after_style() {
        let prompt = build_prompt(Some(" Be brief "), Some(" Use Japanese "), &[], "");
        let contract = prompt
            .find("Write a concise git commit message for the changes below.")
            .unwrap();
        let style = prompt.find("\n\nBe brief\n\n").unwrap();
        let host = prompt
            .find(
                "Additional host instructions (follow these too, unless the style above says otherwise):\nUse Japanese",
            )
            .unwrap();
        let json = prompt
            .find("\n\nReturn JSON only with a single field 'message'.")
            .unwrap();
        let files = prompt.find("\n\nFiles changed:").unwrap();
        assert!(contract < style && style < host && host < json && json < files);
        assert!(!prompt.contains("Additional instructions:"));

        let default_style = build_prompt(None, Some("Use Japanese"), &[], "");
        assert!(default_style.contains(
            "\n\nConcise, imperative mood, no trailing period.\n\nAdditional instructions:\nUse Japanese\n\nReturn JSON only"
        ));
        let no_host = build_prompt(None, None, &[], "");
        assert!(!no_host.contains("Additional instructions"));
        let blank_host = build_prompt(None, Some("   "), &[], "");
        assert!(!blank_host.contains("Additional"));
    }

    #[test]
    fn pr_prompt_places_host_instructions_after_style() {
        let dir = tempfile::tempdir().unwrap();
        let git = GitCli::new(dir.path());
        let prompt = pr_prompt(&git, None, Some("Use short titles")).unwrap();
        let contract = prompt.find(PR_CONTRACT).unwrap();
        let style = prompt
            .find("\n\nClear, descriptive title; body explaining what changed and why.\n\n")
            .unwrap();
        let host = prompt
            .find("\n\nAdditional instructions:\nUse short titles\n\nReturn JSON only with fields 'title' and 'body'.\n\nFiles changed:")
            .unwrap();
        assert!(contract < style && style < host);

        std::fs::write(
            dir.path().join("paseo.json"),
            r#"{"metadataGeneration":{"pullRequest":{"instructions":"Use conventional PR titles"}}}"#,
        )
        .unwrap();
        let overridden = pr_prompt(&git, None, Some("Use short titles")).unwrap();
        assert!(overridden.contains(
            "\n\nUse conventional PR titles\n\nAdditional host instructions (follow these too, unless the style above says otherwise):\nUse short titles\n\nReturn JSON only"
        ));
    }

    #[test]
    fn cli_args_use_candidate_model_and_thinking() {
        let dir = tempfile::tempdir().unwrap();
        let args = cli_args(
            dir.path(),
            &["--extra".to_owned()],
            Some("claude-opus-5-5"),
            Some("low"),
        )
        .unwrap();
        assert_eq!(args[0], "--extra");
        assert_eq!(args[1], "--print");
        let model = args.iter().position(|arg| arg == "--model").unwrap();
        assert_eq!(args[model + 1], "claude-opus-5-5");
        assert!(args.contains(&"--thinking=adaptive".to_string()));
        assert!(args.contains(&"--thinking-display=summarized".to_string()));
        assert!(args.contains(&"--effort=low".to_string()));
        assert!(args.contains(&"--tools".to_string()));
        assert!(args.contains(&"--no-session-persistence".to_string()));
        assert!(args.contains(&"--output-format".to_string()));

        let default_args = cli_args(dir.path(), &[], None, None).unwrap();
        let model = default_args
            .iter()
            .position(|arg| arg == "--model")
            .unwrap();
        assert_eq!(default_args[model + 1], "haiku");
        assert!(
            !default_args
                .iter()
                .any(|arg| arg.starts_with("--thinking") || arg.starts_with("--effort"))
        );

        let disabled = cli_args(dir.path(), &[], Some("claude-opus-5"), Some("off")).unwrap();
        assert!(disabled.contains(&"--thinking=disabled".to_string()));
        assert!(!disabled.iter().any(|arg| arg.starts_with("--effort")));
        assert!(cli_args(dir.path(), &[], Some("claude-opus-5-5"), Some("off")).is_err());
    }

    #[test]
    fn cli_args_ignore_unknown_generation_thinking_option() {
        let dir = tempfile::tempdir().unwrap();
        let args = cli_args(dir.path(), &[], Some("claude-opus-5-5"), Some("bogus")).unwrap();
        assert!(
            !args
                .iter()
                .any(|arg| arg.starts_with("--thinking") || arg.starts_with("--effort"))
        );
    }

    #[test]
    fn cli_args_merge_existing_settings_once() {
        let dir = tempfile::tempdir().unwrap();
        let args = cli_args(
            dir.path(),
            &["--settings".to_owned(), r#"{"a":1}"#.to_owned()],
            Some("claude-opus-5-5"),
            None,
        )
        .unwrap();
        let settings_positions: Vec<_> = args
            .iter()
            .enumerate()
            .filter(|(_, arg)| arg.as_str() == "--settings" || arg.starts_with("--settings="))
            .collect();
        assert_eq!(settings_positions.len(), 1, "{args:?}");
        let index = settings_positions[0].0;
        let value = args
            .get(index + 1)
            .map(String::as_str)
            .or_else(|| args[index].strip_prefix("--settings="))
            .expect("settings value");
        let value: Value = serde_json::from_str(value).unwrap();
        assert_eq!(value["a"], 1);
        assert_eq!(value["fastMode"], false);
    }

    #[test]
    fn attempt_timeout_uses_the_remaining_shared_deadline() {
        let now = Instant::now();
        let deadline = now + Duration::from_secs(120);
        assert_eq!(
            attempt_timeout(deadline, now),
            Some(Duration::from_secs(120))
        );
        assert_eq!(attempt_timeout(now, now), None);
    }

    #[test]
    fn pr_prompt_reads_paseo_json_from_repository_root() {
        let dir = tempfile::tempdir().unwrap();
        let status = std::process::Command::new("git")
            .current_dir(dir.path())
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(["init", "-q"])
            .status()
            .unwrap();
        assert!(status.success());
        std::fs::write(
            dir.path().join("paseo.json"),
            r#"{"metadataGeneration":{"pullRequest":{"instructions":"Use root PR style"}}}"#,
        )
        .unwrap();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        let git = GitCli::new(&sub);
        let prompt = pr_prompt(&git, None, Some("Use short titles")).unwrap();
        assert!(prompt.contains("\n\nUse root PR style\n\n"), "{prompt}");
        assert!(
            prompt.contains(
                "Additional host instructions (follow these too, unless the style above says otherwise):\nUse short titles"
            ),
            "{prompt}"
        );
        assert!(!prompt.contains("Additional instructions:"));
    }

    #[test]
    fn pr_generation_falls_back_when_first_result_is_invalid() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let counter = dir.path().join("calls");
        let models_log = dir.path().join("models.log");
        let claude_config = dir.path().join("claude-config");
        std::fs::create_dir(&claude_config).unwrap();
        let script = dir.path().join("fake-claude.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  printf '%s\n' '2.1.999 (Claude Code)'
  exit 0
fi
model=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--model" ]; then model="$arg"; fi
  prev="$arg"
done
printf '%s\n' "$model" >> "$FAKE_MODELS"
n=0
if [ -f "$FAKE_COUNTER" ]; then n=$(cat "$FAKE_COUNTER"); fi
n=$((n + 1))
echo "$n" > "$FAKE_COUNTER"
if [ "$n" -eq 1 ]; then
  printf '%s' '{"result":"{\"title\":\"Bad\",\"body\":\" \"}"}'
else
  printf '%s' '{"result":"{\"title\":\"Second title\",\"body\":\"Second body\"}"}'
fi
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let config = serde_json::json!({
            "agents": {
                "providers": {
                    "claude": {
                        "command": [script.to_string_lossy()],
                        "env": {
                            "FAKE_COUNTER": counter.to_string_lossy(),
                            "FAKE_MODELS": models_log.to_string_lossy(),
                            "CLAUDE_CONFIG_DIR": claude_config.to_string_lossy()
                        }
                    }
                },
                "metadataGeneration": {
                    "providers": [
                        {"provider": "claude", "model": "claude-opus-5-5"},
                        {"provider": "claude", "model": "claude-sonnet-5-5"}
                    ]
                }
            }
        });
        std::fs::write(dir.path().join("config.json"), config.to_string()).unwrap();
        let result = ClaudeCliCommitMessageGenerator
            .generate_in_daemon(
                CommitMessageRequest {
                    cwd: dir.path().to_owned(),
                    prompt: format!("{PR_CONTRACT}\n\nReturn JSON only"),
                    selection: None,
                },
                dir.path(),
            )
            .unwrap();
        assert_eq!(
            parse_pr_text(&result),
            Some(("Second title".into(), "Second body".into()))
        );
        assert_eq!(std::fs::read_to_string(&counter).unwrap().trim(), "2");
        assert_eq!(
            std::fs::read_to_string(&models_log)
                .unwrap()
                .lines()
                .collect::<Vec<_>>(),
            ["claude-opus-5-5", "claude-sonnet-5-5"]
        );
    }

    #[test]
    fn automatic_generation_falls_back_to_the_focused_selection() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let log = dir.path().join("models.log");
        let script = dir.path().join("fake-claude.sh");
        std::fs::write(
            &script,
            r#"#!/bin/sh
if [ "$1" = "--version" ]; then
  printf '%s\n' '2.1.999 (Claude Code)'
  exit 0
fi
model=""
prev=""
for arg in "$@"; do
  if [ "$prev" = "--model" ]; then model="$arg"; fi
  prev="$arg"
done
printf '%s\n' "$model" >> "$FAKE_MODELS"
if [ "$model" = "claude-haiku-5-5" ]; then
  exit 1
fi
printf '%s' '{"result":"{\"message\":\"Use focused model\"}"}'
"#,
        )
        .unwrap();
        std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
        let claude_config = dir.path().join("claude-config");
        std::fs::create_dir(&claude_config).unwrap();
        let config = serde_json::json!({
            "agents": {
                "providers": {
                    "claude": {
                        "command": [script.to_string_lossy()],
                        "env": {
                            "FAKE_MODELS": log.to_string_lossy(),
                            "CLAUDE_CONFIG_DIR": claude_config.to_string_lossy()
                        }
                    }
                }
            }
        });
        std::fs::write(dir.path().join("config.json"), config.to_string()).unwrap();

        let result = ClaudeCliCommitMessageGenerator
            .generate_in_daemon(
                CommitMessageRequest {
                    cwd: dir.path().to_owned(),
                    prompt: "Write a concise git commit message".into(),
                    selection: Some(GenerationSelection {
                        provider: "claude".into(),
                        model: Some("claude-opus-5-5".into()),
                        thinking_option_id: Some("high".into()),
                    }),
                },
                dir.path(),
            )
            .unwrap();
        assert_eq!(result, "Use focused model");
        let models = std::fs::read_to_string(&log).unwrap();
        assert_eq!(
            models.lines().collect::<Vec<_>>(),
            ["claude-haiku-5-5", "claude-opus-5-5"]
        );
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
