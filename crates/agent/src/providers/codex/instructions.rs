//! Tells a thread when Paseo's instructions changed since its start (upstream
//! `codex/instruction-snapshot.ts`). Codex itself keeps those of the start.

use std::fmt::Write as _;

use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use super::super::session::ProviderLaunchSpec;
use super::super::stdio_rpc::JsonRpcProcess;
use super::{CONTROL_TIMEOUT, commands};

const INJECT_SINCE: [u32; 3] = [0, 121, 0];
const TOO_OLD: &str = "Update Codex to 0.121.0 or newer to apply agent instruction updates.";
const METHOD_NOT_FOUND: i64 = -32601;

pub(super) struct Instructions {
    snapshot: String,
    digest: String,
    supported: bool,
    /// Which snapshot which thread has.
    receipt: Option<Value>,
}

impl Instructions {
    pub(super) fn new(spec: &ProviderLaunchSpec, user_agent: &str) -> Self {
        let own = spec.system_prompt.as_deref().unwrap_or_default().trim();
        let snapshot = json!({ "version": 1, "instructions": own }).to_string();
        let mut digest = String::new();
        for byte in Sha256::digest(&snapshot) {
            let _ = write!(digest, "{byte:02x}");
        }
        Self {
            snapshot,
            digest,
            supported: commands::version(user_agent).is_none_or(|version| version >= INJECT_SINCE),
            receipt: spec.instruction_receipt.clone(),
        }
    }

    /// Fails when a new thread could not be told about changes later on.
    pub(super) fn check_new(&self, spec: &ProviderLaunchSpec) -> Result<(), String> {
        if spec.plugin_instructions && !self.supported {
            return Err(TOO_OLD.to_owned());
        }
        Ok(())
    }

    pub(super) fn receipt(&self) -> Option<Value> {
        self.receipt.clone()
    }

    /// The thread starts with the instructions.
    pub(super) fn started(&mut self, thread: &str) {
        self.receipt = Some(json!({ "threadId": thread, "digest": self.digest }));
    }

    /// Tells the thread, unless it knows them.
    pub(super) async fn apply(&mut self, rpc: &JsonRpcProcess, thread: &str) -> Result<(), String> {
        if let Some(receipt) = &self.receipt
            && receipt["threadId"] == thread
            && receipt["digest"] == *self.digest
        {
            return Ok(());
        }
        if !self.supported {
            return Err(TOO_OLD.to_owned());
        }
        let text = format!(
            "This is the complete current set of Paseo-supplied instructions. It supersedes all earlier Paseo-supplied instructions in the conversation, including earlier snapshots. An empty instruction string means there are no current Paseo-supplied instructions. Provider and collaboration instructions remain in effect.\n\n<paseo_instruction_snapshot>{}</paseo_instruction_snapshot>",
            self.snapshot
        );
        let params = json!({
            "threadId": thread,
            "items": [{
                "type": "message",
                "role": "developer",
                "content": [{ "type": "input_text", "text": text }],
            }],
        });
        let sent = rpc.request("thread/inject_items", params, CONTROL_TIMEOUT);
        sent.await.map_err(|error| {
            if error.code == Some(METHOD_NOT_FOUND) {
                TOO_OLD.to_owned()
            } else {
                format!("Codex thread/inject_items failed: {error}")
            }
        })?;
        self.started(thread);
        Ok(())
    }
}
