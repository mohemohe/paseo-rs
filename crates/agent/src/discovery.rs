//! Prompt-free model discovery over Claude Code's initialize handshake.
use crate::process::spawn_child_serialized;
use crate::{
    ClaudeCliLauncher, ClaudeControlError, ClaudeControlRequest, ClaudeControlRequestInner,
    ClaudeControlResponsePayload, ClaudeError, ClaudeInboundFrame, ClaudeOutboundFrame,
    ClaudeSessionOptions, ClaudeWireCodec, normalize_claude_runtime_model_id,
};
use serde_json::Value;
use std::{collections::BTreeMap, process::Stdio, time::Duration};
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
        .or_else(std::env::home_dir)
        .ok_or_else(|| {
            ClaudeError::io("resolve home", std::io::Error::other("no home directory"))
        })?;
    let mut spec = launcher.build_spec(&ClaudeSessionOptions {
        cwd,
        command_args: command_args.to_vec(),
        env: env.clone(),
        internal: true, // disableAllHooks
        ..Default::default()
    })?;
    // SDK 0.3.326 omits --mcp-config for an empty server map.
    spec.args.extend(
        [
            "--tools=",
            "--setting-sources=user",
            "--strict-mcp-config",
            "--no-session-persistence",
        ]
        .map(String::from),
    );
    let mut command = Command::new(&spec.program);
    command
        .args(spec.args)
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
    let result = timeout(WAIT, initialize(&mut stdin, &mut stdout)).await;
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
) -> Result<Vec<DiscoveredModel>, ClaudeError> {
    const ID: &str = "discover-models";
    let frame = ClaudeOutboundFrame::ControlRequest(ClaudeControlRequest {
        request_id: ID.into(),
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
            if reply.response.request_id() != ID {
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
            let models = success
                .response
                .as_ref()
                .and_then(|raw| raw.get("models"))
                .and_then(Value::as_array)
                .ok_or_else(|| ClaudeControlError::MalformedResponse {
                    request_id: success.request_id,
                    reason: "expected initialize models array".into(),
                })?;
            return Ok(models
                .iter()
                .filter_map(|row| {
                    let value = row["resolvedModel"]
                        .as_str()
                        .or_else(|| row["value"].as_str());
                    normalize_claude_runtime_model_id(value).map(|id| DiscoveredModel { id })
                })
                .collect());
        }
    }
}
