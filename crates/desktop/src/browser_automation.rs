//! Browser automation over one-way script evaluation and page IPC.
//! CDP's trusted input is approximated with DOM pointer, mouse, drag, wheel and
//! keyboard events, focus, editing commands and explicit keyboard defaults.
//! This cannot grant user activation or make synthetic events trusted.

mod args;
mod scripts;
#[cfg(test)]
mod tests;

use Command::*;
use paseo_protocol::browser::{
    BrowserAutomationCommandName as Command, BrowserAutomationError as Error,
    BrowserAutomationErrorCode as Code, BrowserAutomationExecuteRequest as Request,
    BrowserAutomationExecuteResponsePayload as Response,
};
use serde_json::{Value, json};
use std::collections::BTreeMap;

/// Commands this host implements, advertised in browser.host.register.request.
pub(crate) const SUPPORTED_COMMANDS: &[Command] = &[
    ListTabs, NewTab, Snapshot, Click, Fill, Wait, Type, Keypress, Navigate, Back, Forward, Reload,
    Select, Hover, Drag, Logs, Evaluate, Scroll, CloseTab,
];

pub(crate) fn init_script() -> String {
    scripts::INIT.to_owned()
}

#[derive(Debug, Clone, PartialEq, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TabInfo {
    pub browser_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    pub url: String,
    pub title: String,
    pub is_active: bool,
    pub is_loading: bool,
}

// A load notification arrives after the mutable host borrow has ended.
// Keep only a handle to the tab registry, never the whole State.
type EvaluateWait = Box<dyn Fn(&str) -> Result<(), String>>;

pub(crate) trait WaitEvaluator {
    fn wait_evaluator(&self, browser_id: String) -> EvaluateWait;
}

impl WaitEvaluator for crate::state::State {
    fn wait_evaluator(&self, browser_id: String) -> EvaluateWait {
        let tabs = self.browser_tabs.clone();
        Box::new(move |script| tabs.borrow().evaluate(&browser_id, script))
    }
}

pub(crate) trait AutomationHost: WaitEvaluator {
    fn tabs(&self) -> Vec<TabInfo>;
    fn evaluate(&mut self, browser_id: &str, script: &str) -> Result<(), String>;
    fn load_url(&mut self, browser_id: &str, url: &str) -> Result<(), String>;
    fn history_available(&mut self, browser_id: &str, forward: bool) -> Option<bool>;
    fn reload(&mut self, browser_id: &str) -> Result<(), String>;
    fn new_tab(
        &mut self,
        workspace_id: Option<&str>,
        url: Option<&str>,
    ) -> Result<(String, Option<String>), String>;
    fn close_tab(&mut self, browser_id: &str) -> bool;
}

const WAIT_REPLY_GRACE_MS: u64 = 500;

struct PendingWait {
    args: Value,
    epoch_deadline: u128,
    evaluate: EvaluateWait,
}

struct Pending {
    browser_id: String,
    workspace_id: Option<String>,
    command: Command,
    deadline: u64,
    wait: Option<PendingWait>,
}

impl Pending {
    fn navigation(&self) -> bool {
        matches!(self.command, Navigate | Back | Forward | Reload)
    }
}

#[derive(Default)]
pub(crate) struct AutomationRunner {
    pending: BTreeMap<String, Pending>,
}

fn error(code: Code, message: impl Into<String>) -> Error {
    Error {
        code,
        message: message.into(),
        retryable: code == Code::BrowserTimeout,
    }
}

fn unknown(message: impl Into<String>) -> Error {
    error(Code::BrowserUnknownError, message)
}

fn response(request_id: String, outcome: Result<Value, Error>) -> Response {
    Response {
        request_id,
        outcome,
        dialogs: None,
    }
}

fn timeout() -> Error {
    error(Code::BrowserTimeout, "Browser command timed out.")
}

impl AutomationRunner {
    pub(crate) fn start(
        &mut self,
        mut request: Request,
        now_ms: u64,
        host: &mut dyn AutomationHost,
    ) -> Option<Response> {
        match self.dispatch(&mut request, now_ms, host) {
            Ok(None) => None,
            Ok(Some(result)) => Some(response(request.request_id, Ok(result))),
            Err(err) => Some(response(request.request_id, Err(err))),
        }
    }

    fn dispatch(
        &mut self,
        request: &mut Request,
        now_ms: u64,
        host: &mut dyn AutomationHost,
    ) -> Result<Option<Value>, Error> {
        let started = std::time::SystemTime::now();
        let command = request.command.command;
        let args = &mut request.command.args;
        if !SUPPORTED_COMMANDS.contains(&command) {
            return Err(error(
                Code::BrowserUnsupported,
                "Command is not supported by the WKWebView host.",
            ));
        }
        if self.pending.contains_key(&request.request_id) {
            return Err(unknown("Duplicate browser requestId."));
        }
        args::validate(command, args).map_err(unknown)?;
        let workspace = request.workspace_id.as_deref();
        if command == NewTab {
            let url = args["url"].as_str();
            let (id, created_workspace) = host.new_tab(workspace, url).map_err(unknown)?;
            return Ok(Some(json!({"command":command, "browserId":id,
                "workspaceId":created_workspace.as_deref().or(workspace), "url":url.unwrap_or("about:blank")})));
        }
        let mut tabs = host.tabs();
        if let Some(workspace) = workspace {
            tabs.retain(|tab| tab.workspace_id.as_deref().is_none_or(|id| id == workspace));
        }
        if command == ListTabs {
            return Ok(Some(json!({"command":command, "tabs":tabs})));
        }
        let id = args["browserId"]
            .as_str()
            .ok_or_else(|| unknown("Missing browserId"))?;
        let missing = || {
            error(
                Code::BrowserTabNotFound,
                format!("Browser tab {id} not found."),
            )
        };
        let tab = tabs
            .into_iter()
            .find(|tab| tab.browser_id == id)
            .ok_or_else(missing)?;
        let duration = if command == Wait {
            args["timeoutMs"].as_u64().unwrap_or(5000)
        } else {
            14_000
        };
        let epoch_deadline = started
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis()
            + u128::from(duration);
        let call_id = &request.request_id;
        match command {
            CloseTab => {
                if !host.close_tab(id) {
                    return Err(missing());
                }
                return Ok(Some(json!({"command":command,"browserId":id})));
            }
            Navigate => host.load_url(id, args["url"].as_str().unwrap_or_default()),
            Reload => host.reload(id),
            Back | Forward => {
                let forward = command == Forward;
                let available = host.history_available(id, forward);
                if available == Some(false) {
                    let direction = if forward { "forward" } else { "back" };
                    return Err(error(
                        Code::BrowserDenied,
                        format!("There is nothing to go {direction} to."),
                    ));
                }
                host.evaluate(
                    id,
                    &scripts::build_with_history(
                        call_id,
                        command,
                        args,
                        epoch_deadline,
                        available.is_none(),
                    ),
                )
            }
            _ => host.evaluate(id, &scripts::build(call_id, command, args, epoch_deadline)),
        }
        .map_err(unknown)?;
        if command == Evaluate {
            host.evaluate(id, &scripts::watchdog(call_id, epoch_deadline))
                .map_err(unknown)?;
        }
        // Allow the page timeout reply to reach the host after polling stops.
        let grace = if command == Wait {
            WAIT_REPLY_GRACE_MS
        } else {
            0
        };
        self.pending.insert(
            request.request_id.clone(),
            Pending {
                browser_id: tab.browser_id,
                workspace_id: tab.workspace_id,
                command,
                deadline: now_ms.saturating_add(duration + grace),
                wait: (command == Wait).then(|| PendingWait {
                    args: args.clone(),
                    epoch_deadline,
                    evaluate: host.wait_evaluator(id.to_owned()),
                }),
            },
        );
        Ok(None)
    }

    pub(crate) fn on_ipc(&mut self, browser_id: &str, body: &str, now_ms: u64) -> Vec<Response> {
        self.receive(browser_id, body, now_ms).into_iter().collect()
    }

    fn receive(&mut self, browser_id: &str, body: &str, now_ms: u64) -> Option<Response> {
        let mut wire: Value = serde_json::from_str(body).ok()?;
        if wire["paseoAutomation"] != 1 {
            return None;
        }
        let id = wire["callId"].as_str()?.to_owned();
        let pending = self.pending.get(&id)?;
        if pending.browser_id != browser_id || matches!(pending.command, Navigate | Reload) {
            return None;
        }
        if wire["ok"].as_bool()? {
            let result = wire["result"].as_object_mut()?;
            result.insert("command".into(), json!(pending.command));
            result.insert("browserId".into(), json!(browser_id));
            if pending.command == Snapshot {
                result.remove("workspaceId");
                if let Some(workspace) = &pending.workspace_id {
                    result.insert("workspaceId".into(), json!(workspace));
                }
            }
        }
        wire["requestId"] = json!(id);
        let mut reply: Response = serde_json::from_value(wire).ok()?;
        if now_ms >= pending.deadline {
            reply = response(id.clone(), Err(timeout()));
        } else if let Err(e) = &mut reply.outcome {
            e.retryable = e.code == Code::BrowserTimeout;
        }
        self.pending.remove(&id);
        Some(reply)
    }

    pub(crate) fn on_page_load_started(&mut self, browser_id: &str, now_ms: u64) -> Vec<Response> {
        self.on_page_load(browser_id, None, now_ms)
    }

    pub(crate) fn on_page_load_finished(
        &mut self,
        browser_id: &str,
        url: &str,
        now_ms: u64,
    ) -> Vec<Response> {
        self.on_page_load(browser_id, Some(url), now_ms)
    }

    fn on_page_load(
        &mut self,
        browser_id: &str,
        finished_url: Option<&str>,
        now_ms: u64,
    ) -> Vec<Response> {
        self.finish(|id, p| {
            if p.browser_id != browser_id {
                return None;
            }
            if let Some(wait) = &p.wait {
                let remaining = p
                    .deadline
                    .saturating_sub(now_ms.saturating_add(WAIT_REPLY_GRACE_MS));
                if remaining == 0 {
                    return Some(Err(timeout()));
                }
                let mut args = wait.args.clone();
                args["timeoutMs"] = json!(remaining);
                let script = scripts::build(id, Wait, &args, wait.epoch_deadline);
                return (wait.evaluate)(&script).err().map(|e| Err(unknown(e)));
            }
            let url = finished_url?;
            if !p.navigation() {
                return None;
            }
            if now_ms >= p.deadline {
                return Some(Err(timeout()));
            }
            let mut result = json!({"command":p.command, "browserId":browser_id});
            if p.command == Navigate {
                result["url"] = json!(url);
            }
            Some(Ok(result))
        })
    }

    pub(crate) fn on_tab_closed(&mut self, browser_id: &str) -> Vec<Response> {
        self.finish(|_, p| {
            (p.browser_id == browser_id)
                .then(|| Err(error(Code::BrowserTabClosed, "Browser tab was closed.")))
        })
    }

    pub(crate) fn tick(&mut self, now_ms: u64) -> Vec<Response> {
        self.finish(|_, p| (now_ms >= p.deadline).then(|| Err(timeout())))
    }

    fn finish(
        &mut self,
        complete: impl Fn(&str, &Pending) -> Option<Result<Value, Error>>,
    ) -> Vec<Response> {
        let mut replies = Vec::new();
        self.pending.retain(|id, p| {
            if let Some(outcome) = complete(id, p) {
                replies.push(response(id.clone(), outcome));
                false
            } else {
                true
            }
        });
        replies
    }

    pub(crate) fn next_deadline_ms(&self) -> Option<u64> {
        self.pending.values().map(|p| p.deadline).min()
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.pending.is_empty()
    }
}
