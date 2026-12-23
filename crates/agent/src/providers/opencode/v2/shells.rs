//! The shells that go on after the call that started them (upstream
//! `opencode/v2/background-inventory.ts`).

use std::collections::HashMap;
use std::time::Duration;

use paseo_protocol::ProviderBackgroundTask;
use serde_json::Value;
use tokio::time::Instant;

use super::super::super::import::text;
use super::{Api, HTTP_TIMEOUT, url_encode};

const STOP_TIMEOUT: Duration = Duration::from_secs(15);
const STOP_POLL: Duration = Duration::from_millis(100);

pub(super) struct Shells {
    /// What each of them is for.
    left_running: HashMap<String, Option<String>>,
    shown: Option<Vec<ProviderBackgroundTask>>,
    changed: bool,
}

impl Shells {
    pub(super) fn new() -> Self {
        Self {
            left_running: HashMap::new(),
            shown: None,
            changed: true,
        }
    }

    /// Finds the shells that the calls of a message left running.
    pub(super) fn read(&mut self, message: &Value) {
        let parts = message["content"].as_array().into_iter().flatten();
        for part in parts {
            let state = &part["state"];
            if message["type"] == "assistant"
                && part["type"] == "tool"
                && part["name"] == "shell"
                && state["status"] == "completed"
                && state["metadata"]["status"] == "running"
                && let Some(id) = state["metadata"]["shellID"].as_str()
                && !self.left_running.contains_key(id)
            {
                let what = text(&state["input"]["description"]);
                self.left_running.insert(id.to_owned(), what);
                self.changed = true;
            }
        }
    }

    /// Whether a change of any shell can be one of these.
    pub(super) fn touch(&mut self) -> bool {
        self.changed |= !self.left_running.is_empty();
        self.changed
    }

    pub(super) fn take_changed(&mut self) -> bool {
        std::mem::take(&mut self.changed)
    }

    /// Takes the shells of the server, and returns those to show when they changed.
    pub(super) fn update(
        &mut self,
        session: &str,
        shells: &[Value],
    ) -> Option<Vec<ProviderBackgroundTask>> {
        let live = shells.iter().filter(|shell| {
            shell["status"] == "running" && shell["metadata"]["sessionID"] == session
        });
        let mut items = Vec::new();
        for shell in live {
            let Some(id) = shell["id"].as_str() else {
                continue;
            };
            if let Some(what) = self.left_running.get(id) {
                items.push(ProviderBackgroundTask {
                    task_id: id.to_owned(),
                    kind: "shell".to_owned(),
                    description: what.clone(),
                    command: text(&shell["command"]),
                    can_stop: true,
                });
            }
        }
        self.show(items)
    }

    /// Nobody can tell whether the shells still run, or stop them.
    pub(super) fn lost(&mut self) -> Option<Vec<ProviderBackgroundTask>> {
        self.changed = true;
        let mut items = self.shown.clone()?;
        for item in &mut items {
            item.can_stop = false;
        }
        self.show(items)
    }

    /// The server is gone, and the shells with it.
    pub(super) fn end(&mut self) -> Option<Vec<ProviderBackgroundTask>> {
        self.show(Vec::new())
    }

    fn show(&mut self, items: Vec<ProviderBackgroundTask>) -> Option<Vec<ProviderBackgroundTask>> {
        if self.shown.as_ref() == Some(&items) {
            return None;
        }
        self.shown = Some(items.clone());
        Some(items)
    }
}

/// Ends a shell, and waits until the server no longer runs it.
pub(super) async fn stop(api: Api, id: String) -> Result<(), String> {
    let path = format!("/shell/{}?{}", url_encode(&id), api.location);
    api.call("DELETE", &path, None, HTTP_TIMEOUT).await?;
    let deadline = Instant::now() + STOP_TIMEOUT;
    loop {
        let shells = api.listed("/shell").await?;
        let mut same = shells.iter().filter(|shell| shell["id"] == *id);
        if !same.any(|shell| shell["status"] == "running") {
            return Ok(());
        }
        if Instant::now() >= deadline {
            return Err("OpenCode did not stop the shell in time".to_owned());
        }
        tokio::time::sleep(STOP_POLL).await;
    }
}
