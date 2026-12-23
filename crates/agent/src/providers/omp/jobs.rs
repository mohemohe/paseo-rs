//! OMP's background jobs, which an extension of Paseo reports as a status (upstream
//! `omp/integration-extension.ts`).

use paseo_protocol::ProviderBackgroundTask;
use serde_json::Value;

use super::super::extension_file::ExtensionFile;

pub(super) const STATUS_KEY: &str = "paseo:background-work";

/// Lets OMP find its own `APPEND_SYSTEM.md` before Paseo's instructions follow.
const PROMPT: &str = r#"
  pi.on("before_agent_start", (event) => {
    const append = PROMPT;
    return {
      systemPrompt: Array.isArray(event.systemPrompt)
        ? [...event.systemPrompt, append]
        : event.systemPrompt + "\n\n" + append,
    };
  });"#;

const EXTENSION: &str = r#"const STATUS_KEY = "paseo:background-work";
const POLL_INTERVAL_MS = 250;

export default function paseoIntegration(pi) {
  let ctx;
  let timer;
  let lastText;

  function stop() {
    clearInterval(timer);
    timer = undefined;
    ctx = undefined;
    lastText = undefined;
  }

  function publish() {
    try {
      const running = ctx.getAsyncJobSnapshot()?.running ?? [];
      const jobs = running.map((job) => ({
        id: job.id,
        type: job.type,
        label: job.label,
        intent: job.intent,
        command: job.command,
      }));
      const text = JSON.stringify({ v: 1, jobs });
      if (text === lastText) return;
      ctx.ui.setStatus(STATUS_KEY, text);
      lastText = text;
    } catch {
      // Showing the jobs must never break the OMP session.
    }
  }

  function start(sessionCtx) {
    stop();
    if (typeof sessionCtx.getAsyncJobSnapshot !== "function") return;
    ctx = sessionCtx;
    publish();
    timer = setInterval(publish, POLL_INTERVAL_MS);
    timer.unref?.();
  }
  pi.on("session_start", (_event, sessionCtx) => start(sessionCtx));
  pi.on("session_switch", (_event, sessionCtx) => start(sessionCtx));
  pi.on("session_shutdown", () => stop());
"#;

/// The extension every OMP session of Paseo loads.
pub(super) fn extension(prompt: Option<&str>) -> Result<ExtensionFile, String> {
    let mut text = EXTENSION.to_owned();
    if let Some(prompt) = prompt {
        text += &PROMPT.replacen("PROMPT", &Value::from(prompt).to_string(), 1);
    }
    text += "\n}\n";
    ExtensionFile::create("paseo-integration.mjs", &text)
}

/// The jobs of a status, or `None` when it is not one of the extension's.
pub(super) fn read(status: &Value, can_stop: bool) -> Option<Vec<ProviderBackgroundTask>> {
    let status: Value = serde_json::from_str(status.as_str()?).ok()?;
    if status["v"] != 1 {
        return None;
    }
    let text = |job: &Value, key: &str| job[key].as_str().map(str::to_owned);
    status["jobs"]
        .as_array()?
        .iter()
        .filter(|job| job["type"] != "task" && job["id"].as_str().is_some_and(is_safe_id))
        .map(|job| {
            let kind = text(job, "type")?;
            let label = text(job, "label")?;
            let shell = kind == "bash";
            Some(ProviderBackgroundTask {
                task_id: text(job, "id")?,
                kind: if shell { "shell".to_owned() } else { kind },
                command: text(job, "command").or_else(|| shell.then(|| label.clone())),
                description: Some(text(job, "intent").unwrap_or(label)),
                can_stop,
            })
        })
        .collect()
}

/// The id becomes a part of a command.
fn is_safe_id(id: &str) -> bool {
    !id.is_empty()
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || b"_.:-".contains(&byte))
}

/// Whether `/jobs kill` exists. Without it OMP would send the command to the model.
pub(super) fn can_stop(commands: &Value) -> bool {
    let named = |list: &Value, name: &str| -> Option<Value> {
        let list = list.as_array()?;
        list.iter().find(|entry| entry["name"] == name).cloned()
    };
    named(&commands["commands"], "jobs")
        .or_else(|| named(commands, "jobs"))
        .is_some_and(|jobs| named(&jobs["subcommands"], "kill").is_some())
}

/// Whether OMP printed this in reply to `/jobs kill`.
pub(super) fn is_kill_output(event: &Value) -> bool {
    if event["type"] != "command_output" {
        return false;
    }
    let text = crate::strip_ansi(event["text"].as_str().unwrap_or_default());
    let text = text.trim();
    [
        "Cancelled background job ",
        "Could not cancel background job ",
        "No running background job with id ",
        "Async background jobs are unavailable",
    ]
    .iter()
    .any(|start| text.starts_with(start))
}
