//! Hooks whose answers allow or refuse an operation (upstream `collectDecisionHook`).
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::Value;

use super::worktree::{HOOK_TIMEOUT, WorktreeCall};
use super::{PluginLogStream, PluginRuntimeController, Worker};
use crate::services::plugin::caller;

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub(in crate::services::plugin) enum Decision {
    Passthrough,
    Allow,
    Deny { message: Option<String> },
}

impl PluginRuntimeController {
    /// Whether an operation has to ask, or first has to wait for a required plugin.
    pub(in crate::services::plugin) fn may_decide(&self, hook: &'static str) -> bool {
        self.required.pending() || !self.workers_for(WorktreeCall::Hook(hook)).is_empty()
    }

    /// Asks each plugin in turn. `None` marks a plugin that failed to answer.
    pub(in crate::services::plugin) async fn decisions(
        &self,
        hook: &'static str,
        payload: Value,
    ) -> Vec<(String, Option<Vec<Decision>>)> {
        let mut answers = Vec::new();
        for (id, worker) in self.workers_for(WorktreeCall::Hook(hook)) {
            let decisions = self
                .ask(&id, worker, hook, payload.clone())
                .await
                .inspect_err(|error| self.log_hook_failure(&id, hook, error))
                .ok();
            answers.push((id, decisions));
        }
        answers
    }

    /// The decisions of one plugin.
    pub(in crate::services::plugin) async fn ask<T: DeserializeOwned>(
        &self,
        id: &str,
        worker: Worker,
        hook: &'static str,
        payload: Value,
    ) -> Result<Vec<T>, String> {
        let plugin = id.to_owned();
        let answer = caller::spawn_blocking(move || {
            worker.invoke(&plugin, WorktreeCall::Hook(hook), payload, HOOK_TIMEOUT)
        })
        .await
        .map_err(|error| error.to_string())??;
        serde_json::from_value(answer.unwrap_or_default())
            .map_err(|_| format!("Expected array of decisions from lifecycle hook {hook}"))
    }

    pub(in crate::services::plugin) fn log_hook_failure(&self, id: &str, hook: &str, error: &str) {
        self.append_log(
            id,
            PluginLogStream::Stderr,
            format!("Lifecycle hook {hook} failed: {error}"),
        );
    }
}
