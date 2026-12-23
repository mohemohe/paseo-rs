//! Claude result rows, in the order displayed by Paseo's turn footer.

use crate::wire::ClaudeResultMessage;
use paseo_protocol::{AgentMetric, AgentMetricTone};
use serde_json::Value;

#[derive(Default)]
pub(crate) struct ClaudeResultMeter {
    pub(crate) runtime_model: Option<String>,
    total_cost_usd: Option<f64>,
}

impl ClaudeResultMeter {
    pub(crate) fn observe(
        &mut self,
        result: &ClaudeResultMessage,
        configured_model: Option<&str>,
    ) -> Vec<AgentMetric> {
        // A resumed query can start with prior spend. A crash can report zero,
        // so only a positive total establishes or replaces the baseline.
        let cost = result
            .total_cost_usd
            .filter(|usd| usd.is_finite() && *usd > 0.0)
            .and_then(|total| self.total_cost_usd.replace(total).map(|old| total - old));

        let mut rows = Vec::new();
        if let Some(model) = self.runtime_model.as_deref().or(configured_model)
            && !model.is_empty()
        {
            rows.push(metric("Model", model.to_owned()));
        }
        for (label, key) in [
            ("Elapsed", "duration_ms"),
            ("Model time", "duration_api_ms"),
            ("TTFT", "ttft_ms"),
        ] {
            if let Some(ms) = amount(result.raw.get(key)) {
                rows.push(metric(label, format_duration(ms)));
            }
        }
        if let Some(steps) = amount(result.raw.get("num_turns"))
            && steps > 1.0
        {
            rows.push(metric("Steps", steps.to_string()));
        }
        // Main-loop usage only. Cache reads and writes count towards the
        // prompt denominator, never the displayed input token count.
        if let Some(usage) = &result.usage
            && let Some(input) = amount(usage.get("input_tokens"))
            && let Some(output) = amount(usage.get("output_tokens"))
        {
            if input + output > 0.0 {
                rows.push(metric(
                    "Tokens",
                    format!("{} ↑ · {} ↓", format_tokens(input), format_tokens(output)),
                ));
            }
            let read = amount(usage.get("cache_read_input_tokens")).unwrap_or_default();
            let write = amount(usage.get("cache_creation_input_tokens")).unwrap_or_default();
            let prompt = input + read + write;
            if prompt > 0.0 {
                let percent = (read / prompt * 100.0).round();
                let mut cache = metric("Cache", format!("{percent}%"));
                cache.tone = (percent >= 50.0).then_some(AgentMetricTone::Ok);
                rows.push(cache);
            }
        }
        if let Some(usd) = cost.filter(|usd| *usd > 0.0) {
            rows.push(metric("Cost", format_cost(usd)));
        }
        rows
    }
}

pub(crate) fn amount(value: Option<&Value>) -> Option<f64> {
    // Normalize negative zero so it formats as "0", as in JavaScript.
    value?
        .as_f64()
        .filter(|n| n.is_finite() && *n >= 0.0)
        .map(f64::abs)
}

pub(crate) fn metric(label: &str, value: String) -> AgentMetric {
    AgentMetric {
        label: label.to_owned(),
        value,
        tone: None,
    }
}

pub(crate) fn format_duration(ms: f64) -> String {
    if ms > 0.0 && ms < 50.0 {
        return "<0.1s".to_owned();
    }
    let tenths = (ms / 100.0).round();
    if tenths < 600.0 {
        return format!("{:.1}s", tenths / 10.0);
    }
    let seconds = (ms / 1000.0).round();
    format!("{}m {}s", (seconds / 60.0).floor(), seconds % 60.0)
}

pub(crate) fn format_tokens(tokens: f64) -> String {
    let count = tokens.round();
    if count < 1000.0 {
        return count.to_string();
    }
    let tenths = (count / 100.0).round();
    if tenths < 10_000.0 {
        format!("{:.1}K", tenths / 10.0)
    } else {
        format!("{:.1}M", (count / 100_000.0).round() / 10.0)
    }
}

pub(crate) fn format_cost(usd: f64) -> String {
    if usd < 0.0005 {
        return "<$0.001".to_owned();
    }
    let (digits, scale) = if usd < 0.9995 { (3, 8.0) } else { (2, 4.0) };
    // JS toFixed rounds exact ties up. For a binary float, a decimal
    // halfway value is exactly halfway after multiplying by 2^digits.
    let rounded = if (usd * scale).fract() == 0.5 {
        usd.next_up()
    } else {
        usd
    };
    format!("${rounded:.digits$}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ClaudeInboundFrame, ClaudeWireCodec};
    use serde_json::json;

    fn result(mut raw: Value) -> ClaudeResultMessage {
        raw["type"] = json!("result");
        raw["uuid"] = json!("r1");
        raw["session_id"] = json!("s1");
        if raw.get("subtype").is_none() {
            raw["subtype"] = json!("success");
        }
        let ClaudeInboundFrame::Result(result) =
            ClaudeWireCodec::decode_line(&raw.to_string()).expect("valid result frame")
        else {
            panic!("expected a result");
        };
        result
    }

    #[test]
    fn turn_rows_use_main_loop_usage_and_provider_timings_in_display_order() {
        let mut meter = ClaudeResultMeter::default();
        meter.observe(&result(json!({"total_cost_usd": 0.05})), None);
        let turn = result(json!({
            "duration_ms": 62_500, "duration_api_ms": 12_350, "ttft_ms": 25,
            "num_turns": 4, "total_cost_usd": 0.08,
            "usage": {
                "input_tokens": 1250, "output_tokens": 40,
                "cache_read_input_tokens": 1000, "cache_creation_input_tokens": 250
            },
            "modelUsage": {"other": {"inputTokens": 5000, "outputTokens": 8000}}
        }));
        assert_eq!(
            meter.observe(&turn, Some("opus")),
            [
                metric("Model", "opus".into()),
                metric("Elapsed", "1m 3s".into()),
                metric("Model time", "12.4s".into()),
                metric("TTFT", "<0.1s".into()),
                metric("Steps", "4".into()),
                metric("Tokens", "1.3K ↑ · 40 ↓".into()),
                metric("Cache", "40%".into()),
                metric("Cost", "$0.030".into()),
            ]
        );
    }

    #[test]
    fn durations_round_tenths_before_switching_to_minutes() {
        for (ms, expected) in [
            (0.0, "0.0s"),
            (1.0, "<0.1s"),
            (49.9, "<0.1s"),
            (50.0, "0.1s"),
            (12_350.0, "12.4s"),
            (59_949.0, "59.9s"),
            (59_950.0, "1m 0s"),
            (125_500.0, "2m 6s"),
            (3_725_000.0, "62m 5s"),
        ] {
            assert_eq!(format_duration(ms), expected, "{ms}");
        }
    }

    #[test]
    fn tokens_round_before_selecting_the_unit() {
        for (tokens, expected) in [
            (0.0, "0"),
            (999.0, "999"),
            (999.5, "1.0K"),
            (1000.0, "1.0K"),
            (1_250.0, "1.3K"),
            (999_949.0, "999.9K"),
            (999_950.0, "1.0M"),
            (1_250_000.0, "1.3M"),
            (2_500_000_000.0, "2500.0M"),
        ] {
            assert_eq!(format_tokens(tokens), expected, "{tokens}");
        }
    }

    #[test]
    fn cost_precision_matches_to_fixed_including_exact_ties() {
        for (usd, expected) in [
            (0.0004, "<$0.001"),
            (0.0005, "$0.001"),
            (0.0625, "$0.063"),
            (0.9994, "$0.999"),
            (0.9995, "$1.00"),
            (1.125, "$1.13"),
            (1.005, "$1.00"),
            (1234.5, "$1234.50"),
        ] {
            assert_eq!(format_cost(usd), expected, "{usd}");
        }
    }

    #[test]
    fn invalid_or_missing_measurements_hide_only_their_rows() {
        let mut meter = ClaudeResultMeter::default();
        assert!(meter.observe(&result(json!({})), None).is_empty());
        let malformed = result(json!({
            "duration_ms": -1, "duration_api_ms": "4", "ttft_ms": null, "num_turns": 1,
            "usage": {"output_tokens": 9, "cache_read_input_tokens": 99},
            "total_cost_usd": -1
        }));
        assert_eq!(
            meter.observe(&malformed, Some("sonnet")),
            [metric("Model", "sonnet".into())]
        );
        let partial = result(json!({
            "duration_ms": -0.0, "ttft_ms": -1, "num_turns": 0,
            "usage": {"input_tokens": 50, "output_tokens": -1}
        }));
        assert_eq!(
            meter.observe(&partial, None),
            [metric("Elapsed", "0.0s".into())]
        );
    }

    #[test]
    fn token_and_cache_rows_have_independent_denominators_and_rounded_tone() {
        let rows = |usage| {
            let result = result(json!({"usage": usage}));
            ClaudeResultMeter::default().observe(&result, None)
        };
        assert!(rows(json!({"input_tokens": 0, "output_tokens": 0})).is_empty());
        assert_eq!(
            rows(json!({"input_tokens": 0, "output_tokens": 9})),
            [metric("Tokens", "0 ↑ · 9 ↓".into())]
        );
        assert_eq!(
            rows(json!({"input_tokens": 1, "output_tokens": 0,
            "cache_read_input_tokens": -3, "cache_creation_input_tokens": "bad"})),
            [
                metric("Tokens", "1 ↑ · 0 ↓".into()),
                metric("Cache", "0%".into())
            ]
        );
        for (read, percent, tone) in [
            (98, "49%", None),
            (99, "50%", Some(AgentMetricTone::Ok)),
            (100, "50%", Some(AgentMetricTone::Ok)),
        ] {
            assert_eq!(
                rows(json!({"input_tokens": 0, "output_tokens": 0,
                "cache_read_input_tokens": read, "cache_creation_input_tokens": 200 - read})),
                [AgentMetric {
                    label: "Cache".into(),
                    value: percent.into(),
                    tone
                }]
            );
        }
    }

    #[test]
    fn cost_uses_the_last_positive_query_total_even_after_a_crash() {
        let mut meter = ClaudeResultMeter::default();
        for (total, expected) in [
            (0.05, None),
            (0.08, Some("$0.030")),
            (0.08, None),
            (0.0, None),
            (0.10, Some("$0.020")),
            (0.01, None),
            (0.015, Some("$0.005")),
        ] {
            let result = result(json!({
                "total_cost_usd": total,
                "subtype": if total == 0.0 { "error_during_execution" } else { "success" }
            }));
            let rows = meter.observe(&result, None);
            assert_eq!(
                rows,
                expected
                    .map(|value| metric("Cost", value.into()))
                    .as_slice()
            );
        }
    }
}
