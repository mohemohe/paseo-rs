//! How the turns of a live Pi or Oh My Pi session end, and what they report then (upstream
//! `pi/agent.ts`, `omp/agent.ts` and their `metrics.ts` and `usage-poller.ts`).

use std::sync::{Arc, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use paseo_protocol::{AgentStreamEvent, AgentUsage};
use serde_json::{Value, json};
use tokio::sync::mpsc::UnboundedSender;
use tokio::sync::oneshot;

use super::common::{turn_canceled, turn_completed, turn_failed};
use super::stdio_rpc::JsonlRpcProcess;
use super::turn_metrics::{Tokens, TurnMeter, session_metrics};

/// The clock of the events, in Unix milliseconds.
pub(super) fn now_ms() -> f64 {
    let elapsed = SystemTime::now().duration_since(UNIX_EPOCH);
    elapsed.unwrap_or_default().as_millis() as f64
}

const STATS_TIMEOUT: Duration = Duration::from_secs(10);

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

/// Reports the session's totals after a turn, which only the provider itself knows.
pub(super) fn report_stats(
    provider: &str,
    turn_id: Option<String>,
    last_reply: Option<Tokens>,
    rpc: &Weak<JsonlRpcProcess>,
    events: &UnboundedSender<AgentStreamEvent>,
) {
    let Some(rpc) = rpc.upgrade() else { return };
    let (provider, events) = (provider.to_owned(), events.clone());
    tokio::spawn(async move {
        let request = json!({ "type": "get_session_stats" });
        let stats = rpc.request(request, STATS_TIMEOUT).await;
        drop::<Arc<_>>(rpc);
        let Ok(stats) = stats else { return };
        if let Some(usage) = session_usage(&stats) {
            let _ = events.send(AgentStreamEvent::UsageUpdated {
                provider: provider.clone(),
                usage,
                turn_id,
            });
        }
        let metrics = session_metrics(&stats, last_reply);
        if !metrics.is_empty() {
            let _ = events.send(AgentStreamEvent::SessionMetricsUpdated { provider, metrics });
        }
    });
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
