//! Browser automation over one-way script evaluation and page IPC.
//! Native input uses page-prepared targets with a synthetic DOM fallback.

mod args;
mod input;
mod scripts;
#[cfg(test)]
mod tests;
mod upload;

use crate::browser_webview::{
    FullDocumentSize, NativeDialog, ScreenshotError, ScreenshotImage, ScreenshotTarget,
};
use Command::*;
use base64::{Engine, engine::general_purpose::STANDARD};
pub(crate) use input::{Input, SendInput};
use paseo_protocol::browser::{
    BrowserAutomationCommandName as Command, BrowserAutomationError as Error,
    BrowserAutomationErrorCode as Code, BrowserAutomationExecuteRequest as Request,
    BrowserAutomationExecuteResponsePayload as Response, BrowserDialogAction, BrowserDialogEvent,
    BrowserDialogType,
};
use serde_json::{Value, json};
use std::{collections::BTreeMap, rc::Rc};

/// Commands this host implements, advertised in browser.host.register.request.
pub(crate) const SUPPORTED_COMMANDS: &[Command] = &[
    ListTabs, NewTab, Snapshot, Click, Fill, Wait, Type, Keypress, Navigate, Back, Forward, Reload,
    Screenshot, Upload, Select, Hover, Drag, Logs, Evaluate, Scroll, Resize, CloseTab,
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

pub(crate) type Capture = Box<dyn Fn(ScreenshotTarget) -> Result<(), String>>;

pub(crate) trait AutomationHost: WaitEvaluator {
    fn native_input(&self, _id: &str) -> Option<SendInput> {
        None
    }
    fn dialog_capture(&self, _id: &str, _restore: bool) -> Option<DialogCapture> {
        None
    }
    fn capture(&self, browser_id: &str, call_id: &str) -> Result<Option<Capture>, String>;
    fn upload_root(&self, workspace_id: &str) -> Option<&str>;
    fn resize(&mut self, browser_id: &str, width: u32, height: u32);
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

const MAX_DIALOGS: usize = 20;
const WAIT_REPLY_GRACE_MS: u64 = 500;
// AppKit returns before WebKit processes the batch. Use the host clock even
// when background pages throttle timers. A mouseup alone cannot settle a
// click or drop: its default action can still open a beforeunload panel.
const POINTER_SETTLE_MS: u64 = 400;

struct DeferredScript {
    args: Value,
    epoch_deadline: u128,
    evaluate: EvaluateWait,
}

impl DeferredScript {
    fn input_fallback(&self, id: &str, command: Command) -> Result<(), String> {
        (self.evaluate)(&scripts::input_fallback(
            id,
            command,
            &self.args,
            self.epoch_deadline,
        ))
    }
}

// Shared by all outstanding commands on the same tab.
pub(crate) struct DialogCapture(pub Box<dyn Fn()>);

impl Drop for DialogCapture {
    fn drop(&mut self) {
        (self.0)();
    }
}

enum Step {
    Prepare {
        send: SendInput,
        fallback: DeferredScript,
    },
    Pointer {
        result: Value,
        until: u64,
        hover: Option<DeferredScript>,
    },
    // Layout sampling in the fallback can still be interrupted by navigation.
    HoverFallback(Value),
    Page,
    Wait(DeferredScript),
    Measure(Capture),
    Capturing(ScreenshotTarget),
    Upload(Value),
}

struct Pending {
    browser_id: String,
    workspace_id: Option<String>,
    command: Command,
    deadline: u64,
    step: Step,
    capture: Option<Rc<DialogCapture>>,
    dialogs: Vec<BrowserDialogEvent>,
}

impl Pending {
    fn complete(&mut self, mut reply: Response) -> Response {
        if !self.dialogs.is_empty() {
            reply.dialogs = Some(std::mem::take(&mut self.dialogs));
        }
        reply
    }

    fn navigation(&self) -> bool {
        matches!(self.command, Navigate | Back | Forward | Reload)
    }

    fn pointer_outcome(&self, now_ms: u64) -> Option<Result<Value, Error>> {
        match &self.step {
            Step::Pointer { result, .. } | Step::HoverFallback(result) => {
                Some(if now_ms >= self.deadline {
                    Err(timeout())
                } else {
                    Ok(result.clone())
                })
            }
            _ => None,
        }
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
        retryable: matches!(code, Code::BrowserTimeout | Code::ScreenshotNoFrame),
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

fn full_page_size(value: &Value) -> Result<FullDocumentSize, Error> {
    let dimension = |name: &str| {
        value[name]
            .as_f64()
            .filter(|n| *n > 0.)
            .map(|n| n.ceil().min(16_384.) as u32)
            .ok_or_else(|| {
                error(
                    Code::BrowserUnsupported,
                    "browser_screenshot fullPage returned no data",
                )
            })
    };
    Ok(FullDocumentSize {
        width: dimension("width")?,
        height: dimension("height")?,
    })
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
        let mut workspace = request.workspace_id.as_deref();
        if matches!(command, Resize | Upload) {
            workspace = workspace.map(str::trim).filter(|id| !id.is_empty());
        }
        if command == Resize && workspace.is_none() {
            return Err(error(
                Code::BrowserDenied,
                "Cannot resize a browser tab without a workspace context.",
            ));
        }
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
                if command == Resize {
                    format!("No browser tab found for ID: {id}")
                } else {
                    format!("Browser tab {id} not found.")
                },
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
        let capture = if matches!(command, CloseTab | Resize) {
            None
        } else if let Some(other) = self.pending.values().find(|p| p.browser_id == id) {
            other.capture.clone()
        } else {
            host.dialog_capture(id, command != Navigate).map(Rc::new)
        };
        let mut step = Step::Page;
        match command {
            Resize => {
                let width = args["width"].as_u64().unwrap_or_default() as u32;
                let height = args["height"].as_u64().unwrap_or_default() as u32;
                host.resize(id, width, height);
                return Ok(Some(
                    json!({"command":command,"browserId":id,"width":width,"height":height}),
                ));
            }
            Screenshot => {
                let capture = host.capture(id, call_id).map_err(unknown)?.ok_or_else(|| {
                    error(
                        Code::BrowserUnsupported,
                        "browser_screenshot requires native capture",
                    )
                })?;
                if args["fullPage"] == true {
                    step = Step::Measure(capture);
                    host.evaluate(id, &scripts::build(call_id, command, args, epoch_deadline))
                } else {
                    step = Step::Capturing(ScreenshotTarget::Viewport);
                    capture(ScreenshotTarget::Viewport)
                }
            }
            Upload => {
                let (page_args, result) = upload::prepare(
                    workspace.and_then(|ws| host.upload_root(ws)),
                    request.cwd.as_deref(),
                    args,
                )?;
                step = Step::Upload(result);
                host.evaluate(
                    id,
                    &scripts::build(call_id, command, &page_args, epoch_deadline),
                )
            }
            CloseTab => {
                // The host removes the view synchronously while State's runner is detached.
                for pending in self.pending.values_mut().filter(|p| p.browser_id == id) {
                    pending.capture = None;
                }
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
                    &scripts::build_mode(
                        call_id,
                        command,
                        args,
                        epoch_deadline,
                        if available.is_none() {
                            scripts::Mode::Normal
                        } else {
                            scripts::Mode::KnownHistory
                        },
                    ),
                )
            }
            Click | Hover | Drag | Keypress | Type => {
                let mode = if let Some(send) = host.native_input(id) {
                    step = Step::Prepare {
                        send,
                        fallback: DeferredScript {
                            args: args.clone(),
                            epoch_deadline,
                            evaluate: host.wait_evaluator(id.to_owned()),
                        },
                    };
                    scripts::Mode::Prepare
                } else {
                    scripts::Mode::Normal
                };
                host.evaluate(
                    id,
                    &scripts::build_mode(call_id, command, args, epoch_deadline, mode),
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
            step = Step::Wait(DeferredScript {
                args: args.clone(),
                epoch_deadline,
                evaluate: host.wait_evaluator(id.to_owned()),
            });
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
                step,
                capture,
                dialogs: Vec::new(),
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
        let pending = self.pending.get_mut(&id)?;
        if matches!(pending.step, Step::Capturing(_)) {
            return None;
        }
        if pending.browser_id != browser_id || matches!(pending.command, Navigate | Reload) {
            return None;
        }
        if wire["hoverDelivered"] == true && pending.command == Hover {
            let outcome = pending.pointer_outcome(now_ms)?;
            return Some(self.pending.remove(&id)?.complete(response(id, outcome)));
        }
        if matches!(pending.step, Step::Pointer { .. }) {
            return None;
        }
        if wire["ok"].as_bool()? {
            if let Step::Upload(result) = &pending.step {
                wire["result"] = result.clone();
            }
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
        if let Some(dialogs) = &mut reply.dialogs {
            let remaining = MAX_DIALOGS - pending.dialogs.len();
            pending.dialogs.extend(dialogs.drain(..).take(remaining));
        }
        if now_ms >= pending.deadline {
            reply.outcome = Err(timeout());
        } else if let Err(e) = &mut reply.outcome {
            e.retryable = e.code == Code::BrowserTimeout;
        } else if matches!(pending.step, Step::Prepare { .. })
            && let Step::Prepare { send, fallback } =
                std::mem::replace(&mut pending.step, Step::Page)
            && let Ok(result) = &reply.outcome
        {
            match input::prepare(pending.command, &fallback.args, result) {
                None => reply.outcome = Err(unknown("Missing browser input coordinates.")),
                Some(input) => {
                    if send(input).is_err() {
                        match fallback.input_fallback(&id, pending.command) {
                            Ok(()) => {
                                if pending.command == Hover {
                                    pending.step = Step::HoverFallback(result.clone());
                                }
                                return None;
                            }
                            Err(err) => reply.outcome = Err(unknown(err)),
                        }
                    } else if matches!(pending.command, Click | Hover | Drag) {
                        pending.step = Step::Pointer {
                            result: result.clone(),
                            until: now_ms.saturating_add(POINTER_SETTLE_MS),
                            hover: (pending.command == Hover).then_some(fallback),
                        };
                        return None;
                    }
                }
            }
        } else if let (Step::Measure(capture), Ok(metrics)) = (&pending.step, &reply.outcome) {
            match full_page_size(metrics).and_then(|size| {
                let target = ScreenshotTarget::FullDocument(size);
                capture(target).map_err(unknown)?;
                Ok(target)
            }) {
                Ok(target) => {
                    pending.step = Step::Capturing(target);
                    return None;
                }
                Err(err) => reply.outcome = Err(err),
            }
        }
        Some(self.pending.remove(&id)?.complete(reply))
    }

    pub(crate) fn on_screenshot(
        &mut self,
        browser_id: &str,
        id: String,
        result: Result<ScreenshotImage, ScreenshotError>,
        now_ms: u64,
    ) -> Option<Response> {
        let pending = self.pending.get(&id)?;
        let Step::Capturing(target) = pending.step else {
            return None;
        };
        if pending.browser_id != browser_id {
            return None;
        }
        let outcome = if now_ms >= pending.deadline {
            Err(timeout())
        } else {
            match result {
                Ok(image) if !image.png.is_empty() && image.width > 0 && image.height > 0 => {
                    let (width, height) = match target {
                        ScreenshotTarget::Viewport => (image.width, image.height),
                        ScreenshotTarget::FullDocument(size) => {
                            (size.width.min(image.width), size.height.min(image.height))
                        }
                    };
                    Ok(json!({
                        "command":Screenshot, "browserId":browser_id, "mimeType":"image/png",
                        "dataBase64":STANDARD.encode(image.png), "width":width,"height":height
                    }))
                }
                Err(ScreenshotError::FullPageUnsupported) => Err(error(
                    Code::BrowserUnsupported,
                    "browser_screenshot fullPage requires full-document capture support",
                )),
                Err(ScreenshotError::Failed(message)) => Err(unknown(message)),
                Err(ScreenshotError::NoFrame) | Ok(_) => Err(error(
                    Code::ScreenshotNoFrame,
                    "The tab has not painted yet. Retry the screenshot.",
                )),
            }
        };
        Some(self.pending.remove(&id)?.complete(response(id, outcome)))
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
            if finished_url.is_none()
                && let Some(outcome) = p.pointer_outcome(now_ms)
            {
                return Some(outcome);
            }
            if let Step::Wait(wait) = &p.step {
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

    pub(crate) fn on_dialog(
        &mut self,
        browser_id: &str,
        dialog: NativeDialog,
        now_ms: u64,
    ) -> Vec<Response> {
        let cancelled = dialog.kind == BrowserDialogType::BeforeUnload
            && dialog.action == BrowserDialogAction::Dismissed;
        let event = BrowserDialogEvent {
            kind: dialog.kind,
            action: dialog.action,
            message: dialog.message,
            default_value: dialog.default_value,
            timestamp: dialog.timestamp_ms as f64,
            prompt_text: None,
        };
        self.finish(|_, p| {
            if p.browser_id != browser_id {
                return None;
            }
            if now_ms >= p.deadline {
                return Some(Err(timeout()));
            }
            if p.dialogs.len() < MAX_DIALOGS {
                p.dialogs.push(event.clone());
            }
            if cancelled && matches!(p.command, Click | Drag) {
                return p.pointer_outcome(now_ms);
            }
            (cancelled && p.navigation()).then(|| {
                Err(unknown(
                    "Navigation was cancelled by the page's beforeunload handler.",
                ))
            })
        })
    }

    pub(crate) fn on_tab_closed(&mut self, browser_id: &str) -> Vec<Response> {
        self.finish(|_, p| {
            (p.browser_id == browser_id)
                .then(|| Err(error(Code::BrowserTabClosed, "Browser tab was closed.")))
        })
    }

    pub(crate) fn tick(&mut self, now_ms: u64) -> Vec<Response> {
        self.finish(|id, p| {
            if now_ms >= p.deadline {
                return Some(Err(timeout()));
            }
            let Step::Pointer {
                result,
                until,
                hover,
            } = &p.step
            else {
                return None;
            };
            if now_ms < *until {
                return None;
            }
            let Some(fallback) = hover else {
                // Never replay a click or drag that WebKit may have delivered.
                return Some(Ok(result.clone()));
            };
            let error = fallback.input_fallback(id, Hover).err();
            p.step = Step::HoverFallback(result.clone());
            error.map(|e| Err(unknown(e)))
        })
    }

    fn finish(
        &mut self,
        complete: impl Fn(&str, &mut Pending) -> Option<Result<Value, Error>>,
    ) -> Vec<Response> {
        let mut replies = Vec::new();
        self.pending.retain(|id, p| {
            if let Some(outcome) = complete(id, p) {
                replies.push(p.complete(response(id.clone(), outcome)));
                false
            } else {
                true
            }
        });
        replies
    }

    pub(crate) fn next_deadline_ms(&self) -> Option<u64> {
        self.pending
            .values()
            .map(|p| match &p.step {
                Step::Pointer { until, .. } => p.deadline.min(*until),
                _ => p.deadline,
            })
            .min()
    }

    pub(crate) fn is_idle(&self) -> bool {
        self.pending.is_empty()
    }
}
