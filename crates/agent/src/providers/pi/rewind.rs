//! Going back to an earlier prompt of a Pi session, with commands of Paseo's own extension
//! (upstream `runPiTreeExtensionCommand` and `requestEntryCapture`).

use std::collections::HashMap;

use serde_json::{Value, json};
use tokio::sync::oneshot;

use super::super::session::StoredPrompt;
use super::*;
use crate::rewind::{ClaudeRewindCut, ClaudeRewindOutcome};

const PROMPTS_COMMAND: &str = "paseo_capture_entries";
const TREE_COMMAND: &str = "paseo_tree";
/// Not for the user.
pub(super) const COMMANDS: [&str; 2] = [PROMPTS_COMMAND, TREE_COMMAND];
/// Starts the notifications that carry a result.
const RESULT: &str = "PASEO_COMMAND_RESULT ";
const RESULT_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) type Pending = HashMap<String, oneshot::Sender<Result<Value, String>>>;

/// The part of the extension that registers the commands.
pub(super) const EXTENSION: &str = r#"  function command(name, description, run) {
    pi.registerCommand(name, {
      description,
      handler: async (args, ctx) => {
        const payload = JSON.parse(args);
        const report = (result) =>
          ctx.ui.notify("PASEO_COMMAND_RESULT " + JSON.stringify({ requestId: payload.requestId, ...result }), "info");
        try {
          report({ result: await run(payload, ctx) });
        } catch (error) {
          report({ error: error instanceof Error ? error.message : String(error) });
        }
      },
    });
  }
  const text = (content) =>
    typeof content === "string"
      ? content
      : (Array.isArray(content) ? content : [])
          .filter((part) => part?.type === "text" && typeof part.text === "string")
          .map((part) => part.text)
          .join("\n\n");
  command("paseo_capture_entries", "Internal Paseo entry capture bridge", (_payload, ctx) =>
    ctx.sessionManager
      .getBranch()
      .filter((entry) => entry.type === "message" && entry.message?.role === "user")
      .map((entry) => ({ id: entry.id, text: text(entry.message.content) })),
  );
  command("paseo_tree", "Internal Paseo tree navigation bridge", async ({ targetId }, ctx) => {
    const result = await ctx.navigateTree(targetId, { summarize: false });
    if (result?.cancelled) throw new Error("An extension cancelled the rewind");
    // Pi reopens a session at its last entry, so record the rewind on the new branch to keep it.
    pi.appendEntry("paseo_rewind", { targetId });
    return null;
  });
"#;

/// Whether the event carries the result of a command, which then goes to who waits for it.
pub(super) fn take_result(event: &Value, pending: &mut Pending) -> bool {
    let message = event["message"].as_str().unwrap_or_default();
    let Some(result) = message.strip_prefix(RESULT) else {
        return false;
    };
    let mut result: Value = serde_json::from_str(result).unwrap_or_default();
    let waiting = result["requestId"]
        .as_str()
        .and_then(|id| pending.remove(id));
    if let Some(waiting) = waiting {
        let _ = waiting.send(match result["error"].as_str() {
            Some(error) => Err(error.to_owned()),
            None => Ok(result["result"].take()),
        });
    }
    true
}

impl PiAgentSession {
    async fn run_command(&self, name: &str, mut payload: Value) -> Result<Value, String> {
        let id = new_id();
        payload["requestId"] = json!(id);
        let (tx, result) = oneshot::channel();
        lock(&self.shared).commands_run.insert(id.clone(), tx);
        let command = json!({ "type": "prompt", "message": format!("/{name} {payload}") });
        let sent = self.rpc.request(command, RPC_TIMEOUT).await;
        let result = match sent {
            Ok(_) => match tokio::time::timeout(RESULT_TIMEOUT, result).await {
                Ok(Ok(result)) => result,
                _ => Err("Pi did not answer Paseo's extension in time".to_owned()),
            },
            Err(error) => Err(error.message),
        };
        lock(&self.shared).commands_run.remove(&id);
        result
    }

    /// The prompts on the current branch of the session, in order.
    pub async fn stored_prompts(&self) -> Result<Vec<StoredPrompt>, String> {
        let entries = self.run_command(PROMPTS_COMMAND, json!({})).await?;
        let prompts = entries
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|entry| {
                Some(StoredPrompt {
                    id: entry["id"].as_str()?.to_owned(),
                    turn_id: None,
                    text: entry["text"].as_str().unwrap_or_default().to_owned(),
                })
            });
        Ok(prompts.collect())
    }

    /// Continues from before the prompt, in the same session.
    pub async fn rewind(&mut self, message_id: &str) -> ClaudeRewindOutcome {
        let payload = json!({ "targetId": message_id });
        match self.run_command(TREE_COMMAND, payload).await {
            Ok(_) => ClaudeRewindOutcome::Applied {
                cut: ClaudeRewindCut::AtTarget,
                new_session_id: self.session_id().unwrap_or_default(),
            },
            // A failed navigation may still have moved the session.
            Err(error) => ClaudeRewindOutcome::Unknown(error),
        }
    }
}
