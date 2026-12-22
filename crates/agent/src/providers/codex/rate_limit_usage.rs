//! Account limits from `account/rateLimits/updated`.
//!
//! Ported from upstream `agent/providers/codex/rate-limit-usage.ts`. The window ids are those
//! of `plugins/codex-usage-source`, whose fetched reports take the observation.

use paseo_protocol::{OptionalNullable, UsageBalance, UsageBalanceUnit, UsageTone};
use serde_json::Value;

use crate::providers::session::{ObservedAccountUsage, ObservedAccountWindow};

/// The usage source id upstream's `plugins/codex-usage-source` registers.
const CODEX_USAGE_SOURCE_ID: &str = "codex";

/// `None` when the snapshot is malformed or names no limit.
pub(super) fn read(snapshot: &Value) -> Option<ObservedAccountUsage> {
    if !snapshot.is_object() {
        return None;
    }
    let limit_id = text(snapshot, "limitId")?;
    // Only names the window, but a malformed one makes the snapshot invalid.
    text(snapshot, "limitName")?;
    let plan_label = text(snapshot, "planType")?;
    let scope = limit_id
        .filter(|id| *id != "codex")
        .map(|id| format!("limit:{}:", encode_uri_component(id)))
        .unwrap_or_default();

    let mut windows = Vec::new();
    for (slot, unknown) in [
        ("primary", "unknown_primary"),
        ("secondary", "unknown_secondary"),
    ] {
        windows.extend(slot_window(&snapshot[slot], &scope, unknown));
    }
    windows.extend(individual_limit(&snapshot["individualLimit"]));
    let balances: Vec<_> = credits(&snapshot["credits"]).into_iter().collect();
    if windows.is_empty() && balances.is_empty() {
        return None;
    }
    Some(ObservedAccountUsage {
        source_id: CODEX_USAGE_SOURCE_ID,
        windows,
        balances,
        plan_label: plan_label.map(str::to_owned),
    })
}

/// A nullish number; the outer `None` means another type.
fn number(value: &Value, key: &str) -> Option<Option<f64>> {
    match value.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(value) => value.as_f64().map(Some),
    }
}

/// A nullish string, trimmed, blank as absent; the outer `None` means another type.
fn text<'a>(value: &'a Value, key: &str) -> Option<Option<&'a str>> {
    match value.get(key) {
        None | Some(Value::Null) => Some(None),
        Some(value) => value
            .as_str()
            .map(|text| Some(text.trim()).filter(|text| !text.is_empty())),
    }
}

fn reset_ms(seconds: Option<f64>) -> Option<i64> {
    seconds.map(|seconds| (seconds * 1000.0) as i64)
}

fn slot_window(raw: &Value, scope: &str, unknown: &str) -> Option<ObservedAccountWindow> {
    let used_pct = number(raw, "usedPercent")??;
    let duration = number(raw, "windowDurationMins")?.map(|minutes| minutes * 60.0);
    let resets_at_ms = reset_ms(number(raw, "resetsAt")?);
    // Upstream `durationWindowName`.
    let name = match duration.filter(|seconds| *seconds > 0.0) {
        None => unknown.to_owned(),
        Some(604_800.0) => "weekly".to_owned(),
        Some(18_000.0) => "five_hour".to_owned(),
        Some(seconds) => format!("{seconds}s"),
    };
    Some(ObservedAccountWindow {
        id: format!("{scope}{name}"),
        used_pct,
        remaining_pct: (100.0 - used_pct).max(0.0),
        resets_at_ms,
    })
}

fn individual_limit(raw: &Value) -> Option<ObservedAccountWindow> {
    let used = number(raw, "usedPercent")?;
    let remaining = number(raw, "remainingPercent")?;
    let resets_at_ms = reset_ms(number(raw, "resetsAt")?);
    let used_pct = used.or_else(|| remaining.map(|left| (100.0 - left).clamp(0.0, 100.0)))?;
    Some(ObservedAccountWindow {
        id: "individual_limit".to_owned(),
        used_pct,
        remaining_pct: remaining.unwrap_or_else(|| (100.0 - used_pct).max(0.0)),
        resets_at_ms,
    })
}

fn credits(raw: &Value) -> Option<UsageBalance> {
    let balance = match raw.get("balance")? {
        Value::String(text) => text.trim().parse().ok()?,
        value => value.as_f64()?,
    };
    balance.is_finite().then(|| UsageBalance {
        id: "credits".to_owned(),
        label: "Credits".to_owned(),
        short_label: None,
        used: OptionalNullable::Missing,
        remaining: OptionalNullable::Value(balance),
        limit: OptionalNullable::Missing,
        unit: UsageBalanceUnit::Credits,
        resets_at: OptionalNullable::Missing,
        // Upstream `balanceToneFromRemaining`.
        tone: Some(if balance <= 0.0 {
            UsageTone::Danger
        } else {
            UsageTone::Ok
        }),
    })
}

/// JavaScript's `encodeURIComponent`, which the plugin builds the same ids with.
fn encode_uri_component(text: &str) -> String {
    use std::fmt::Write;
    text.bytes().fold(String::new(), |mut encoded, byte| {
        if byte.is_ascii_alphanumeric() || b"-_.!~*'()".contains(&byte) {
            encoded.push(char::from(byte));
        } else {
            let _ = write!(encoded, "%{byte:02X}");
        }
        encoded
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn window(id: &str, used_pct: f64, resets_at_ms: Option<i64>) -> ObservedAccountWindow {
        ObservedAccountWindow {
            id: id.to_owned(),
            used_pct,
            remaining_pct: 100.0 - used_pct,
            resets_at_ms,
        }
    }

    #[test]
    fn reads_the_limits_credits_and_plan() {
        let usage = read(&json!({
            "limitId": "codex",
            "limitName": null,
            "planType": "pro",
            "primary": {"usedPercent": 24, "windowDurationMins": 300, "resetsAt": 1795725600},
            "secondary": {"usedPercent": 92, "windowDurationMins": 10080, "resetsAt": 1795917600},
            "individualLimit": {"limit": "100", "used": "15", "remainingPercent": 85,
                                "resetsAt": 1796000000},
            "credits": {"hasCredits": true, "unlimited": false, "balance": "42.5"}
        }))
        .unwrap();
        assert_eq!(usage.source_id, "codex");
        assert_eq!(usage.plan_label.as_deref(), Some("pro"));
        assert_eq!(
            usage.windows,
            [
                window("five_hour", 24.0, Some(1_795_725_600_000)),
                window("weekly", 92.0, Some(1_795_917_600_000)),
                window("individual_limit", 15.0, Some(1_796_000_000_000)),
            ]
        );
        assert_eq!(
            serde_json::to_value(&usage.balances).unwrap(),
            json!([{"id": "credits", "label": "Credits", "remaining": 42.5,
                    "unit": "credits", "tone": "ok"}])
        );
    }

    #[test]
    fn a_named_limit_has_its_own_windows() {
        let usage = read(&json!({
            "limitId": "codex_bengalfox/1",
            "limitName": "Codex Spark",
            "primary": {"usedPercent": 70, "windowDurationMins": 300, "resetsAt": null},
            "secondary": {"usedPercent": 5, "windowDurationMins": 60}
        }))
        .unwrap();
        assert_eq!(
            usage.windows,
            [
                window("limit:codex_bengalfox%2F1:five_hour", 70.0, None),
                window("limit:codex_bengalfox%2F1:3600s", 5.0, None),
            ]
        );
    }

    #[test]
    fn malformed_parts_are_ignored() {
        let usage = read(&json!({
            "primary": {"usedPercent": 10, "windowDurationMins": null, "resetsAt": null},
            "secondary": "malformed",
            "credits": {"balance": "   "}
        }))
        .unwrap();
        assert_eq!(usage.windows, [window("unknown_primary", 10.0, None)]);
        assert!(usage.balances.is_empty());
        for empty in [json!(null), json!({}), json!({"planType": "pro"})] {
            assert!(read(&empty).is_none(), "{empty}");
        }
    }
}
