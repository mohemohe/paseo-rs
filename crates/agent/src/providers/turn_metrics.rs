//! Turn metrics of providers whose replies each carry their usage and timing, live or replayed from
//! a transcript, as Pi's and Oh My Pi's do (upstream `providers/turn-metrics.ts`, `pi/metrics.ts`, `omp/metrics.ts`).

use std::collections::HashMap;

use paseo_protocol::{AgentMetric, AgentMetricTone};
use serde_json::Value;

use crate::metrics::{amount, format_cost, format_duration, format_tokens, metric};

const MIN_SPEED_DURATION_MS: f64 = 100.0;
/// A faster rate comes from a bad timestamp, not a fast model.
const MAX_TOKENS_PER_SECOND: f64 = 5000.0;

/// Uncached input, output, cache reads and cache writes.
pub(super) type Tokens = [f64; 4];

/// One model request. A missing field is one the provider did not record.
struct Step {
    model: Option<String>,
    tokens: Option<Tokens>,
    cost: Option<f64>,
    duration: Option<f64>,
    ttft: Option<f64>,
    ended_at: Option<f64>,
}

#[derive(Default)]
struct Turn {
    started_at: Option<f64>,
    steps: Vec<Step>,
    tool_runs: Vec<(f64, f64)>,
    /// A run whose time is missing leaves no total to show.
    unrecorded_tools: bool,
    finished: bool,
    ended_on_tools: bool,
    /// The prompt followed a turn that ended on tools. It either steered that turn or began
    /// another one after a stop, and the transcript cannot say which.
    unclear: bool,
}

/// Replays a transcript as turns, each from a prompt to the reply before the next one.
pub(super) struct ReplayedTurns {
    omp: bool,
    turn: Option<Turn>,
}

impl ReplayedTurns {
    pub(super) fn new(omp: bool) -> Self {
        Self { omp, turn: None }
    }

    /// The metrics of the turn that this message closes.
    pub(super) fn observe(&mut self, message: &Value) -> Vec<AgentMetric> {
        match message["role"].as_str() {
            Some("user") => {
                let unclear = self.turn.as_ref().is_some_and(|turn| {
                    turn.ended_on_tools || (turn.unclear && turn.steps.is_empty())
                });
                let closed = self.end();
                self.turn = Some(Turn {
                    started_at: number(&message["timestamp"]),
                    unclear,
                    ..Turn::default()
                });
                return closed;
            }
            Some("assistant") => {
                let step = step(message, self.omp);
                let turn = self.turn.get_or_insert_default();
                turn.steps.push(step);
                let stop = message["stopReason"].as_str().unwrap_or_default();
                let failed = message["errorMessage"]
                    .as_str()
                    .is_some_and(|error| !error.is_empty());
                turn.finished = !failed && !matches!(stop, "toolUse" | "error" | "aborted");
                turn.ended_on_tools = stop == "toolUse";
            }
            // Pi stamps a tool result when the tool finished. OMP does not record its time.
            Some("toolResult") if !self.omp => {
                if let Some(turn) = &mut self.turn {
                    let ended = number(&message["timestamp"]);
                    let run = ended.zip(number(&message["durationMs"]));
                    match run.filter(|(ended, duration)| duration <= ended) {
                        Some((ended, duration)) => turn.tool_runs.push((ended - duration, ended)),
                        None => turn.unrecorded_tools = true,
                    }
                }
            }
            _ => {}
        }
        Vec::new()
    }

    /// The metrics of the open turn. One that failed or was stopped has none, live or replayed.
    pub(super) fn end(&mut self) -> Vec<AgentMetric> {
        self.turn
            .take()
            .filter(|turn| turn.finished && !turn.unclear)
            .map(|turn| {
                let ended_at = turn.steps.last().and_then(|step| step.ended_at);
                measure(turn, ended_at)
            })
            .unwrap_or_default()
    }
}

/// Measures a live turn (upstream `TurnMeter` and `PiFirstTokenTimer`), on the clock of the events.
#[derive(Default)]
pub(super) struct TurnMeter {
    omp: bool,
    turn: Turn,
    running: HashMap<String, f64>,
    /// When the request of the next reply went out, and when its first content came.
    request: Option<(f64, Option<f64>)>,
    last_reply: Option<Tokens>,
}

impl TurnMeter {
    pub(super) fn new(omp: bool) -> Self {
        Self {
            omp,
            ..Self::default()
        }
    }

    pub(super) fn begin(&mut self, now: f64) {
        self.turn = Turn {
            started_at: Some(now),
            ..Turn::default()
        };
        self.running.clear();
        self.request = None;
    }

    pub(super) fn observe(&mut self, event: &Value, now: f64) {
        let is_reply = event["message"]["role"] == "assistant";
        match event["type"].as_str().unwrap_or_default() {
            "turn_start" => self.request = Some((now, None)),
            "message_start" if is_reply => {
                self.request.get_or_insert((now, None));
            }
            "message_update" => {
                let update = &event["assistantMessageEvent"];
                let content = matches!(
                    update["type"].as_str(),
                    Some("text_start" | "thinking_start" | "toolcall_start")
                ) || update["delta"]
                    .as_str()
                    .is_some_and(|delta| !delta.is_empty());
                if let Some((_, first)) = &mut self.request
                    && content
                {
                    first.get_or_insert(now);
                }
            }
            "message_end" if is_reply => {
                let mut step = step(&event["message"], self.omp);
                if let Some((sent, Some(first))) = self.request.take()
                    && !self.omp
                {
                    step.ttft = Some(first - sent);
                }
                self.last_reply = step.tokens;
                self.turn.started_at.get_or_insert(now);
                self.turn.steps.push(step);
            }
            "tool_execution_start" => {
                self.turn.started_at.get_or_insert(now);
                if let Some(id) = event["toolCallId"].as_str() {
                    self.running.insert(id.to_owned(), now);
                }
            }
            "tool_execution_end" => {
                let started = event["toolCallId"]
                    .as_str()
                    .and_then(|id| self.running.remove(id));
                if let Some(started) = started {
                    self.turn.tool_runs.push((started, now));
                }
            }
            _ => {}
        }
    }

    pub(super) fn finish(&mut self, now: f64) -> Vec<AgentMetric> {
        self.running.clear();
        self.request = None;
        measure(std::mem::take(&mut self.turn), Some(now))
    }

    pub(super) fn last_reply(&self) -> Option<Tokens> {
        self.last_reply
    }
}

/// The totals the provider counts itself, which survive the compactions of a transcript (upstream
/// `piSessionMetrics` and `ompSessionMetrics`).
pub(super) fn session_metrics(stats: &Value, last_reply: Option<Tokens>) -> Vec<AgentMetric> {
    let count = |value: &Value| number(value).unwrap_or_default();
    let tokens = &stats["tokens"];
    let mut rows = Vec::new();
    rows.extend(tokens_metric(
        count(&tokens["input"]),
        count(&tokens["output"]),
    ));
    rows.extend(last_reply.and_then(|tokens| cache_metric("Cache (last reply)", tokens)));
    let cost = number(&stats["cost"]).filter(|cost| *cost > 0.0);
    rows.extend(cost.map(|cost| metric("Cost", format_cost(cost))));
    for (label, key) in [
        ("Tool calls", "toolCalls"),
        ("Premium requests", "premiumRequests"),
    ] {
        let value = number(&stats[key]).filter(|value| *value > 0.0);
        rows.extend(value.map(|value| metric(label, value.to_string())));
    }
    rows
}

fn tokens_metric(input: f64, output: f64) -> Option<AgentMetric> {
    (input + output > 0.0).then(|| {
        let value = format!("{} ↑ · {} ↓", format_tokens(input), format_tokens(output));
        metric("Tokens", value)
    })
}

fn cache_metric(label: &str, [input, _, read, write]: Tokens) -> Option<AgentMetric> {
    let prompt = input + read + write;
    (prompt > 0.0).then(|| {
        let percent = (read / prompt * 100.0).round();
        let mut cache = metric(label, format!("{percent}%"));
        cache.tone = (percent >= 50.0).then_some(AgentMetricTone::Ok);
        cache
    })
}

fn number(value: &Value) -> Option<f64> {
    amount(Some(value))
}

fn step(reply: &Value, omp: bool) -> Step {
    let label = |key: &str| reply[key].as_str().filter(|text| !text.is_empty());
    let served = if omp {
        "upstreamModel"
    } else {
        "responseModel"
    };
    let model = label(served).or_else(|| label("model"));
    let level = label("thinkingLevel").filter(|level| !omp && *level != "off");
    let usage = &reply["usage"];
    let count = |key: &str| number(&usage[key]);
    let duration = number(&reply[if omp { "duration" } else { "durationMs" }]);
    let ended_at = number(&reply["timestamp"])
        .zip(duration)
        .map(|(start, duration)| start + duration);
    Step {
        model: model.map(|model| match level {
            Some(level) => format!("{model} ({level})"),
            None => model.to_owned(),
        }),
        tokens: (|| {
            Some([
                count("input")?,
                count("output")?,
                count("cacheRead")?,
                count("cacheWrite")?,
            ])
        })(),
        cost: number(&usage["cost"]["total"]),
        duration,
        ttft: number(&reply["ttft"]).filter(|_| omp),
        ended_at: number(&reply["completedAt"]).filter(|_| omp).or(ended_at),
    }
}

/// `None` when any step lacks the value, so a partial total is never shown.
fn total(steps: &[Step], read: impl Fn(&Step) -> Option<f64>) -> Option<f64> {
    steps.iter().map(read).sum()
}

fn measure(turn: Turn, ended_at: Option<f64>) -> Vec<AgentMetric> {
    let steps = &turn.steps;
    let Some(last) = steps.last() else {
        return Vec::new();
    };
    let tokens = (|| {
        let mut sums = [0.0; 4];
        for (index, sum) in sums.iter_mut().enumerate() {
            *sum = total(steps, |step| step.tokens.map(|tokens| tokens[index]))?;
        }
        Some(sums)
    })();
    let model_time = total(steps, |step| step.duration);
    let mut rows = Vec::new();
    if let Some(model) = &last.model {
        rows.push(metric("Model", model.clone()));
    }
    if let Some([_, output, ..]) = tokens
        && let Some(time) = model_time.filter(|time| *time >= MIN_SPEED_DURATION_MS)
    {
        let rate = output / (time / 1000.0);
        if rate <= MAX_TOKENS_PER_SECOND && rate.round() > 0.0 {
            rows.push(metric("Speed", format!("~{} tok/s", rate.round())));
        }
    }
    let elapsed = turn
        .started_at
        .zip(ended_at)
        .map(|(start, end)| end - start)
        .filter(|elapsed| *elapsed >= 0.0);
    let tools = (!turn.unrecorded_tools)
        .then(|| covered(turn.tool_runs))
        .filter(|time| *time > 0.0);
    let ttft_label = if steps.len() == 1 {
        "TTFT"
    } else {
        "Average TTFT"
    };
    let ttft = total(steps, |step| step.ttft).map(|sum| sum / steps.len() as f64);
    for (label, time) in [
        ("Elapsed", elapsed),
        ("Model time", model_time),
        ("Tool time", tools),
        (ttft_label, ttft),
    ] {
        if let Some(time) = time {
            rows.push(metric(label, format_duration(time)));
        }
    }
    if steps.len() > 1 {
        rows.push(metric("Steps", steps.len().to_string()));
    }
    if let Some(tokens) = tokens {
        rows.extend(tokens_metric(tokens[0], tokens[1]));
        rows.extend(cache_metric("Cache", tokens));
    }
    if let Some(cost) = total(steps, |step| step.cost).filter(|cost| *cost > 0.0) {
        rows.push(metric("Cost", format_cost(cost)));
    }
    rows
}

/// The time the runs cover, counting overlapping runs once.
fn covered(mut runs: Vec<(f64, f64)>) -> f64 {
    runs.sort_by(|left, right| left.0.total_cmp(&right.0));
    let (mut sum, mut reached) = (0.0, f64::NEG_INFINITY);
    for (start, end) in runs {
        let start = start.max(reached);
        if end > start {
            sum += end - start;
            reached = end;
        }
    }
    sum
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn pairs(metrics: Vec<AgentMetric>) -> Vec<(String, String)> {
        metrics
            .into_iter()
            .map(|metric| (metric.label, metric.value))
            .collect()
    }

    fn pair(label: &str, value: &str) -> (String, String) {
        (label.into(), value.into())
    }

    fn reply(at: u64, stop: &str) -> Value {
        json!({"role":"assistant","model":"large","thinkingLevel":"high","timestamp":at,
            "durationMs":1000,"stopReason":stop,
            "usage":{"input":10,"output":50,"cacheRead":30,"cacheWrite":0,"cost":{"total":0.01}}})
    }

    #[test]
    fn a_finished_turn_sums_its_replies_and_counts_parallel_tools_once() {
        let mut turns = ReplayedTurns::new(false);
        let tool = |ended: u64| json!({"role":"toolResult","timestamp":ended,"durationMs":2000});
        for message in [
            json!({"role":"user","timestamp":1000}),
            reply(1000, "toolUse"),
            tool(4000),
            tool(5000),
            reply(5000, "stop"),
        ] {
            assert!(turns.observe(&message).is_empty());
        }
        let next = json!({"role":"user","timestamp":9000});
        assert_eq!(
            pairs(turns.observe(&next)),
            [
                pair("Model", "large (high)"),
                pair("Speed", "~50 tok/s"),
                pair("Elapsed", "5.0s"),
                pair("Model time", "2.0s"),
                pair("Tool time", "3.0s"),
                pair("Steps", "2"),
                pair("Tokens", "20 ↑ · 100 ↓"),
                pair("Cache", "75%"),
                pair("Cost", "$0.020"),
            ]
        );
        assert!(turns.end().is_empty(), "a prompt without a reply");
    }

    #[test]
    fn a_stopped_turn_and_the_prompt_that_may_have_steered_it_have_no_metrics() {
        let mut turns = ReplayedTurns::new(false);
        turns.observe(&json!({"role":"user"}));
        turns.observe(&reply(1, "toolUse"));
        assert!(turns.observe(&json!({"role":"user"})).is_empty());
        turns.observe(&reply(2, "stop"));
        assert!(turns.observe(&json!({"role":"user"})).is_empty());
        turns.observe(&reply(3, "stop"));
        assert!(!turns.end().is_empty());
        turns.observe(&reply(4, "aborted"));
        assert!(turns.end().is_empty());
    }

    #[test]
    fn omp_replies_name_the_served_model_and_their_first_token() {
        let mut turns = ReplayedTurns::new(true);
        turns.observe(&json!({"role":"user","timestamp":1000}));
        turns.observe(
            &json!({"role":"assistant","model":"auto","upstreamModel":"large",
            "timestamp":1000,"duration":1500,"ttft":300,"completedAt":3000}),
        );
        assert_eq!(
            pairs(turns.end()),
            [
                pair("Model", "large"),
                pair("Elapsed", "2.0s"),
                pair("Model time", "1.5s"),
                pair("TTFT", "0.3s"),
            ]
        );
    }
}
