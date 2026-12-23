//! How the turns of a live Pi or Oh My Pi session end, and what they report then (upstream
//! `pi/agent.ts`, `omp/agent.ts` and their `metrics.ts` and `usage-poller.ts`).

use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use paseo_protocol::{AgentStreamEvent, AgentUsage};
use serde_json::{Value, json};
use tokio::sync::mpsc::{UnboundedSender, WeakUnboundedSender};
use tokio::sync::oneshot;

use super::common::{
    assistant_message, extract_prompt_parts, new_id, timeline_event, turn_canceled, turn_completed,
    turn_failed,
};
use super::stdio_rpc::JsonlRpcProcess;
use super::turn_metrics::{Tokens, TurnMeter, session_metrics};
use crate::error::ClaudeError;
use crate::prompt::ClaudePromptInput;

/// The clock of the events, in Unix milliseconds.
pub(super) fn now_ms() -> f64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH);
    elapsed.unwrap_or_default().as_millis() as f64
}

const STATS_TIMEOUT: Duration = Duration::from_secs(10);

/// How often a running turn reports its usage.
pub(super) const STATS_INTERVAL: Duration = Duration::from_secs(3);

/// Asks the event loop of a session to end a stopped turn, and tells when it did.
pub(super) type StopSender = UnboundedSender<(String, oneshot::Sender<()>)>;

/// Ends a turn that the provider stopped before it had a reply. The events that came before
/// are handled first, so an end among them can not count for the next turn.
pub(super) async fn end_stopped(stops: &StopSender, turn_id: String) {
    let (done, ended) = oneshot::channel();
    if stops.send((turn_id, done)).is_ok() {
        let _ = ended.await;
    }
}

/// What makes the end of a turn the user's own stop, which providers can report as an error.
pub(super) enum Stopped {
    /// The reply says that it was aborted.
    Aborted,
    /// The user stopped the turn and the reply was aborted or failed.
    Requested(bool),
}

/// What tells the event loop to end a turn, besides an event that says so.
pub(super) enum TurnEnd {
    /// OMP said that the turn ended, and it is idle.
    Idle,
    /// OMP said nothing for too long.
    Silent { aborted: bool },
    /// The provider handled the prompt without a model, as it does its own slash commands.
    Local,
    /// The provider refused the prompt.
    Refused(String),
    /// Pi took the prompt, without telling whether a run follows.
    Answered,
}

pub(super) type EndSender = UnboundedSender<(String, TurnEnd)>;

/// The prompt of a turn, until the provider's agent takes it.
#[derive(Default)]
pub(super) struct Prompt {
    request_id: String,
    started: bool,
    answered: bool,
    /// An extension put a message of its own into the conversation.
    custom: bool,
    /// What a local command printed. It follows the end of its turn.
    outputs: Vec<String>,
    error: Option<String>,
}

impl Prompt {
    pub(super) fn new(request_id: String) -> Self {
        Self {
            request_id,
            ..Self::default()
        }
    }

    /// Notes that Pi took the prompt. Returns whether an extension may have handled it by itself.
    pub(super) fn answered(&mut self) -> bool {
        self.answered = true;
        self.custom && !self.started
    }

    /// Notes an event of the running turn. Returns `true` when it says that no agent runs.
    pub(super) fn observe(&mut self, event: &Value) -> bool {
        match event["type"].as_str() {
            Some("agent_start" | "turn_start") => self.started = true,
            Some("message_start") if event["message"]["role"] == "user" => self.started = true,
            Some("message_end") if event["message"]["role"] == "custom" => {
                self.custom = true;
                return self.answered && !self.started;
            }
            // OMP 18.3 refuses a prompt that it already took with a second response.
            Some("response")
                if event["success"] == false && event["id"] == self.request_id.as_str() =>
            {
                self.error = event["error"].as_str().map(str::to_owned);
                return !self.started;
            }
            Some("prompt_result") if event["id"] == self.request_id.as_str() => {
                match event["agentInvoked"].as_bool() {
                    Some(true) => self.started = true,
                    Some(false) => {
                        self.error = (event["status"] == "error").then(|| {
                            let message = event["error"]["message"].as_str();
                            let message = message.filter(|message| !message.is_empty());
                            message
                                .unwrap_or("The provider rejected the prompt")
                                .to_owned()
                        });
                        return !self.started;
                    }
                    None => {}
                }
            }
            _ => {}
        }
        false
    }

    /// What a command printed, unless it waits for the end of a prompt no agent takes.
    pub(super) fn output(&mut self, event: &Value) -> Option<String> {
        if event["type"] != "command_output" {
            return None;
        }
        let text = crate::strip_ansi(event["text"].as_str()?).trim().to_owned();
        if text.is_empty() {
            return None;
        }
        if self.started {
            return Some(text);
        }
        self.outputs.push(text);
        None
    }

    /// The events that end a prompt no agent took, or `None` once one did.
    pub(super) fn end(
        &mut self,
        provider: &str,
        turn_id: &str,
        meter: &mut TurnMeter,
    ) -> Option<Vec<AgentStreamEvent>> {
        if self.started {
            return None;
        }
        let outputs = std::mem::take(&mut self.outputs).into_iter();
        let mut events: Vec<_> = outputs
            .map(|text| timeline_event(provider, assistant_message(text)))
            .collect();
        let turn_id = Some(turn_id.to_owned());
        events.push(match self.error.take() {
            Some(error) => turn_failed(provider, turn_id, error, None),
            None => end_turn(provider, turn_id, &Value::Null, Stopped::Aborted, meter),
        });
        Some(events)
    }
}

/// Whether the prompt names a command, which can end without an agent.
pub(super) fn is_slash_command(text: &str) -> bool {
    text.trim()
        .strip_prefix('/')
        .and_then(|rest| {
            rest.split_whitespace()
                .next()
                .filter(|_| !rest.starts_with(char::is_whitespace))
        })
        .is_some_and(|name| !name.contains('/'))
}

/// The command that sends a prompt, and whether the prompt names a command.
pub(super) fn prompt_command(kind: &str, input: &ClaudePromptInput) -> (Value, bool) {
    let (text, images) = extract_prompt_parts(input);
    let named = is_slash_command(&text);
    let mut command = json!({ "type": kind, "message": text });
    if !images.is_empty() {
        let images = images.into_iter().map(
            |(mime_type, data)| json!({ "type": "image", "mimeType": mime_type, "data": data }),
        );
        command["images"] = images.collect();
    }
    (command, named)
}

/// Adds a prompt to the running turn. Commands run in a turn of their own.
pub(super) async fn steer(
    rpc: &JsonlRpcProcess,
    input: &ClaudePromptInput,
    timeout: Duration,
) -> Result<String, ClaudeError> {
    let (command, named) = prompt_command("steer", input);
    if named {
        return Err(ClaudeError::CannotSteer {
            reason: "Commands cannot join a running turn".to_owned(),
        });
    }
    match rpc.request(command, timeout).await {
        Ok(_) => Ok(new_id()),
        Err(error) if error.message == "Unknown command: steer" => Err(ClaudeError::CannotSteer {
            reason: error.message,
        }),
        Err(error) => Err(ClaudeError::Unsupported {
            feature: "steer",
            reason: error.message,
        }),
    }
}

/// The end of a turn whose messages are `messages`.
pub(super) fn end_turn(
    provider: &str,
    turn_id: Option<String>,
    messages: &Value,
    stopped: Stopped,
    meter: &mut TurnMeter,
) -> AgentStreamEvent {
    let metrics = meter.finish(now_ms());
    let last = messages
        .as_array()
        .and_then(|messages| messages.iter().rfind(|m| m["role"] == "assistant"));
    if let Some(reply) = last {
        let reason = reply["stopReason"].as_str().unwrap_or_default();
        let aborted = reason.eq_ignore_ascii_case("aborted");
        let error = error_message(reply);
        if match stopped {
            Stopped::Aborted => aborted,
            Stopped::Requested(requested) => requested && (aborted || error.is_some()),
        } {
            return turn_canceled(provider, turn_id, "interrupted");
        }
        if let Some(error) = error {
            return turn_failed(provider, turn_id, error, None);
        }
    }
    let mut event = turn_completed(provider, turn_id);
    if let AgentStreamEvent::TurnCompleted { metrics: shown, .. } = &mut event {
        *shown = (!metrics.is_empty()).then_some(metrics);
    }
    event
}

/// Upstream `formatPiErrorMessage`.
fn error_message(reply: &Value) -> Option<String> {
    let text = |key: &str| reply[key].as_str().filter(|text| !text.is_empty());
    let headline = text("errorMessage")?.trim();
    if headline.is_empty() {
        return None;
    }
    let mut details = Vec::new();
    if let Some(reason) = text("stopReason") {
        details.push(format!("stopReason={reason}"));
    }
    if let Some((provider, model)) = text("provider").zip(text("model")) {
        details.push(format!("model={provider}/{model}"));
    }
    for key in ["responseModel", "responseId"] {
        if let Some(value) = text(key) {
            details.push(format!("{key}={value}"));
        }
    }
    let partial = reply["content"]
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|part| match part["type"].as_str()? {
            "text" => part["text"].as_str(),
            "thinking" => part["thinking"].as_str(),
            _ => None,
        })
        .collect::<Vec<_>>()
        .join("\n\n");
    let partial = partial.trim();
    if !partial.is_empty() {
        let partial: String = partial.chars().take(500).collect();
        details.push(format!("partial={}", json!(partial)));
    }
    Some(if details.is_empty() {
        headline.to_owned()
    } else {
        format!("{headline} ({})", details.join(", "))
    })
}

/// Reports the session's totals, which only the provider itself knows, when they changed.
#[derive(Clone)]
pub(super) struct StatsReporter {
    provider: String,
    rpc: Weak<JsonlRpcProcess>,
    /// The events of a session end when its loop does, so this must not keep them open.
    events: WeakUnboundedSender<AgentStreamEvent>,
    last: Arc<Mutex<Option<AgentUsage>>>,
}

impl StatsReporter {
    pub(super) fn new(
        provider: &str,
        rpc: &Arc<JsonlRpcProcess>,
        events: &UnboundedSender<AgentStreamEvent>,
    ) -> Self {
        Self {
            provider: provider.to_owned(),
            rpc: Arc::downgrade(rpc),
            events: events.downgrade(),
            last: Arc::default(),
        }
    }

    /// Reports what a turn that completed left.
    pub(super) fn completed(&self, turn_id: Option<String>, last_reply: Option<Tokens>) {
        let reporter = self.clone();
        tokio::spawn(async move {
            if let Some(stats) = reporter.read().await {
                reporter.publish(&stats, turn_id, last_reply);
            }
        });
    }

    /// Reports every `interval` while `running` gives the last reply of the running turn.
    pub(super) fn follow(
        &self,
        interval: Duration,
        running: impl Fn() -> Option<Option<Tokens>> + Send + 'static,
    ) {
        let reporter = self.clone();
        tokio::spawn(async move {
            loop {
                tokio::time::sleep(interval).await;
                if running().is_none() {
                    return;
                }
                let stats = reporter.read().await;
                let Some(last_reply) = running() else { return };
                if let Some(stats) = stats {
                    reporter.publish(&stats, None, last_reply);
                }
            }
        });
    }

    async fn read(&self) -> Option<Value> {
        let rpc = self.rpc.upgrade()?;
        let request = json!({ "type": "get_session_stats" });
        rpc.request(request, STATS_TIMEOUT).await.ok()
    }

    fn publish(&self, stats: &Value, turn_id: Option<String>, last_reply: Option<Tokens>) {
        let Some(usage) = session_usage(stats) else {
            return;
        };
        let Some(events) = self.events.upgrade() else {
            return;
        };
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.as_ref() == Some(&usage) {
            return;
        }
        *last = Some(usage.clone());
        let provider = self.provider.clone();
        let _ = events.send(AgentStreamEvent::UsageUpdated {
            provider: provider.clone(),
            usage,
            turn_id,
        });
        let metrics = session_metrics(stats, last_reply);
        if !metrics.is_empty() {
            let event = AgentStreamEvent::SessionMetricsUpdated { provider, metrics };
            let _ = events.send(event);
        }
    }
}

fn session_usage(stats: &Value) -> Option<AgentUsage> {
    let total = |value: &Value| value.as_f64().unwrap_or_default();
    let usage = AgentUsage {
        input_tokens: Some(total(&stats["tokens"]["input"])),
        cached_input_tokens: Some(total(&stats["tokens"]["cacheRead"])),
        output_tokens: Some(total(&stats["tokens"]["output"])),
        total_cost_usd: Some(total(&stats["cost"])),
        context_window_max_tokens: stats["contextUsage"]["contextWindow"].as_f64(),
        context_window_used_tokens: stats["contextUsage"]["tokens"].as_f64(),
    };
    let known = [
        usage.input_tokens,
        usage.cached_input_tokens,
        usage.output_tokens,
        usage.total_cost_usd,
    ]
    .into_iter()
    .flatten()
    .any(|total| total != 0.0)
        || usage.context_window_max_tokens.is_some()
        || usage.context_window_used_tokens.is_some();
    known.then_some(usage)
}
