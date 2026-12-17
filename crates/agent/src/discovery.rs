//! Prompt-free model and slash command discovery over Claude Code's initialize handshake.
use crate::process::spawn_child_serialized;
use crate::{
    ClaudeCliLauncher, ClaudeCommandSpec, ClaudeControlError, ClaudeControlRequest,
    ClaudeControlRequestInner, ClaudeControlResponsePayload, ClaudeError, ClaudeInboundFrame,
    ClaudeOutboundFrame, ClaudeSessionOptions, ClaudeWireCodec, normalize_claude_runtime_model_id,
};
use paseo_protocol::{AgentSlashCommand, SlashCommandKind};
use serde_json::Value;
use std::{collections::BTreeMap, path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::{ChildStdin, ChildStdout, Command},
    time::timeout,
};

const WAIT: Duration = Duration::from_secs(5);
const EXIT_GRACE: Duration = Duration::from_secs(60);

/// Only the normalized id is used. The manifest supplies display metadata.
#[derive(Debug, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: String,
}

pub async fn discover_claude_models(
    launcher: &ClaudeCliLauncher,
    command_args: &[String],
    env: &BTreeMap<String, String>,
) -> Result<Vec<DiscoveredModel>, ClaudeError> {
    let cwd = env
        .get("HOME")
        .map(Into::into)
        .or_else(|| crate::login_shell::var("HOME").map(Into::into))
        .or_else(std::env::home_dir)
        .ok_or_else(|| {
            ClaudeError::io("resolve home", std::io::Error::other("no home directory"))
        })?;
    let spec = launcher
        .build_spec_blocking(&ClaudeSessionOptions {
            cwd,
            command_args: command_args.to_vec(),
            env: env.clone(),
            internal: true, // disableAllHooks
            ..Default::default()
        })
        .await?;
    let models = discover(spec, "discover-models", "models", "user").await?;
    Ok(models
        .iter()
        .filter_map(|row| {
            let value = row["resolvedModel"]
                .as_str()
                .or_else(|| row["value"].as_str());
            normalize_claude_runtime_model_id(value).map(|id| DiscoveredModel { id })
        })
        .collect())
}

/// Probe a draft's project commands without sending a prompt or persisting a session.
pub async fn discover_claude_commands(
    launcher: &ClaudeCliLauncher,
    command_args: &[String],
    env: &BTreeMap<String, String>,
    cwd: &Path,
) -> Result<Vec<AgentSlashCommand>, ClaudeError> {
    let spec = launcher
        .build_spec_blocking(&ClaudeSessionOptions {
            cwd: cwd.to_owned(),
            command_args: command_args.to_vec(),
            env: env.clone(),
            internal: true,
            ..Default::default()
        })
        .await?;
    let commands = discover(spec, "discover-commands", "commands", "user,project,local").await?;
    Ok(slash_commands(&commands))
}

async fn discover(
    mut spec: ClaudeCommandSpec,
    id: &str,
    field: &str,
    sources: &str,
) -> Result<Vec<Value>, ClaudeError> {
    // SDK 0.3.326 omits --mcp-config for an empty server map.
    spec.args.extend(
        [
            "--tools=",
            &format!("--setting-sources={sources}"),
            "--strict-mcp-config",
            "--no-session-persistence",
        ]
        .map(String::from),
    );
    let mut command = Command::new(&spec.program);
    command
        .args(spec.args)
        .envs(crate::login_shell::child_env())
        .envs(spec.env)
        .current_dir(spec.cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    let mut child = spawn_child_serialized(&mut command)
        .map_err(|e| ClaudeError::io("spawn Claude discovery", e))?;
    let mut stdin = child.stdin.take().expect("piped stdin");
    let mut stdout = child.stdout.take().expect("piped stdout");
    let result = timeout(WAIT, initialize(&mut stdin, &mut stdout, id, field)).await;
    drop(stdin);
    // Keep draining stdout while the CLI finishes any in-flight OAuth refresh.
    tokio::spawn(async move {
        let exit = async {
            let _ = tokio::io::copy(&mut stdout, &mut tokio::io::sink()).await;
            let _ = child.wait().await;
        };
        if timeout(EXIT_GRACE, exit).await.is_err() {
            let _ = child.kill().await;
        }
    });
    result.map_err(|_| ClaudeError::InitializeTimeout {
        program: spec.program.display().to_string(),
        timeout_ms: WAIT.as_millis() as u64,
        stderr_tail: String::new(),
    })?
}

async fn initialize(
    stdin: &mut ChildStdin,
    stdout: &mut ChildStdout,
    id: &str,
    field: &str,
) -> Result<Vec<Value>, ClaudeError> {
    let frame = ClaudeOutboundFrame::ControlRequest(ClaudeControlRequest {
        request_id: id.into(),
        request: ClaudeControlRequestInner::Initialize(Default::default()),
    });
    stdin
        .write_all(ClaudeWireCodec::encode_outbound(&frame)?.as_bytes())
        .await
        .map_err(|e| ClaudeError::io("write discovery initialize", e))?;
    let mut codec = ClaudeWireCodec::new();
    let mut buf = [0; 8192];
    loop {
        let n = stdout
            .read(&mut buf)
            .await
            .map_err(|e| ClaudeError::io("read discovery initialize", e))?;
        if n == 0 {
            return Err(ClaudeError::Closed);
        }
        for frame in codec.feed_chunk(&buf[..n])? {
            let ClaudeInboundFrame::ControlResponse(reply) = frame else {
                continue;
            };
            if reply.response.request_id() != id {
                continue;
            }
            let success = match reply.response {
                ClaudeControlResponsePayload::Success(success) => success,
                ClaudeControlResponsePayload::Error(error) => {
                    return Err(ClaudeControlError::Remote {
                        request_id: error.request_id,
                        error: error.error,
                        error_code: error.error_code,
                    }
                    .into());
                }
            };
            if let Some(Value::Array(rows)) = success.response.and_then(|mut raw| raw.remove(field))
            {
                return Ok(rows);
            }
            return Err(ClaudeControlError::MalformedResponse {
                request_id: success.request_id,
                reason: format!("expected initialize {field} array"),
            }
            .into());
        }
    }
}

// Claude's supportedCommands() exposes the initialize list without source metadata.
// Match Paseo's root-only command list, marking the remaining entries as skills.
pub(crate) fn slash_commands(rows: &[Value]) -> Vec<AgentSlashCommand> {
    let mut commands = BTreeMap::new();
    for row in rows {
        let Some(name) = row["name"].as_str() else {
            continue;
        };
        if name.starts_with("__") || name.is_empty() {
            continue;
        }
        commands.entry(name).or_insert_with(|| AgentSlashCommand {
            name: name.into(),
            description: row["description"].as_str().unwrap_or_default().into(),
            argument_hint: row["argumentHint"].as_str().unwrap_or_default().into(),
            kind: Some(match name {
                "clear" | "compact" | "context" | "debug" | "extra-usage" | "heapdump" | "init"
                | "loop" | "schedule" | "usage" => SlashCommandKind::Command,
                _ => SlashCommandKind::Skill,
            }),
        });
    }
    let mut commands: Vec<_> = commands.into_values().collect();
    // ASCII whitespace and punctuation in en-US localeCompare order.
    const SYMBOLS: &str = "\t\n\x0b\x0c\r _-,;:!?.'\"()[]{}@*/\\&#%`^+<=>|~$";
    commands.sort_by_cached_key(|cmd| {
        let primary: Vec<_> = cmd
            .name
            .to_lowercase()
            .chars()
            .map(|c| (SYMBOLS.find(c).unwrap_or(SYMBOLS.len()), c))
            .collect();
        let case: Vec<_> = cmd.name.chars().map(char::is_uppercase).collect();
        // Stable sorting retains the BTreeMap's byte order for equal keys.
        (primary, case)
    });
    commands
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn slash_commands_sort_underscore_before_hyphen() {
        let rows = ["alpha-team", "alpha_team"].map(|name| json!({"name": name}));
        let commands = slash_commands(&rows);
        assert_eq!(commands[0].name, "alpha_team");
        assert_eq!(commands[1].name, "alpha-team");
    }

    #[test]
    fn slash_commands_follow_locale_order() {
        let rows = ["beta", "Alpha", "alpha", "_x", "Zeta"].map(|name| json!({"name": name}));
        let commands = slash_commands(&rows);
        assert_eq!(
            commands
                .iter()
                .map(|cmd| cmd.name.as_str())
                .collect::<Vec<_>>(),
            ["_x", "alpha", "Alpha", "beta", "Zeta"]
        );
    }

    #[test]
    fn slash_commands_filter_internal_names_keep_first_and_classify() {
        let commands = slash_commands(&[
            json!({"name":"review","description":"Review changes","argumentHint":"[path]"}),
            json!({"name":"__remote-workflow"}),
            json!({"name":"compact"}),
            json!({"name":"review","description":"duplicate"}),
        ]);
        assert_eq!(
            commands
                .iter()
                .map(|cmd| cmd.name.as_str())
                .collect::<Vec<_>>(),
            ["compact", "review"]
        );
        assert_eq!(commands[0].kind, Some(SlashCommandKind::Command));
        assert_eq!(commands[1].kind, Some(SlashCommandKind::Skill));
        assert_eq!(commands[1].description, "Review changes");
        assert_eq!(commands[1].argument_hint, "[path]");

        let reported = slash_commands(&[json!({"name":"rewind","description":"provider"})]);
        assert_eq!(reported.len(), 1);
        assert_eq!(reported[0].description, "provider");
    }
}
