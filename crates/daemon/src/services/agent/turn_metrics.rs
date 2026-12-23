//! Upstream agent-manager.ts withTurnMetrics and recordStreamEvent.
use super::{
    AgentServiceInner, AgentStreamEvent, AgentStreamPayload, AgentTimelineItem, TimelineScope,
    create_sqlite_timeline_backend, with_agent_database,
};
use paseo_protocol::AgentMetric;
use std::sync::Arc;

pub(super) fn sanitize(metrics: &mut Vec<AgentMetric>, model: Option<&str>) {
    metrics.retain(|row| !row.label.is_empty());
    metrics.truncate(32);
    for row in metrics.iter_mut() {
        for text in [&mut row.label, &mut row.value] {
            text.truncate(super::utf16_prefix(text, 256).len());
        }
    }
    if let Some(model) = model.filter(|value| !value.is_empty())
        && !metrics
            .iter()
            .any(|row| row.label.eq_ignore_ascii_case("model"))
    {
        metrics.insert(
            0,
            AgentMetric {
                label: "Model".to_owned(),
                value: model.to_owned(),
                tone: None,
            },
        );
    }
}

/// Commit before publishing idle, so a client that immediately refetches history
/// sees the same metrics. A failed write must not swallow the terminal event.
pub(super) async fn stamp(
    inner: &Arc<AgentServiceInner>,
    agent_id: &str,
    event: &mut AgentStreamEvent,
) -> Option<(AgentStreamPayload, i64)> {
    let AgentStreamEvent::TurnCompleted {
        provider,
        turn_id,
        metrics,
        ..
    } = event
    else {
        return None;
    };
    let record = inner.storage.get(agent_id).ok().flatten();
    let model = record.as_ref().and_then(|record| {
        record
            .runtime_info
            .as_ref()
            .and_then(|info| info.model.as_option())
            .or_else(|| record.config.as_option()?.model.as_option())
    });
    let mut rows = metrics.take().unwrap_or_default();
    sanitize(&mut rows, model.map(String::as_str));
    if rows.is_empty() {
        return None;
    }
    let value = serde_json::to_value(&rows).ok()?;
    *metrics = Some(rows);
    let scope = TimelineScope::root(agent_id);
    let turn_id = turn_id.clone();
    let result = with_agent_database(inner.paseo_home.clone(), move |database| {
        let backend = create_sqlite_timeline_backend(database);
        let Some(head) = backend.head(&scope).map_err(|e| e.to_string())? else {
            return Ok(None);
        };
        let footer = backend
            .stamp_turn_metrics(&scope, value, turn_id.as_deref())
            .map_err(|e| e.to_string())?;
        Ok(footer.map(|row| (head.epoch, head.retirement_count, row)))
    })
    .await;
    let (epoch, count, row) = match result {
        Ok(footer) => footer?,
        Err(error) => {
            eprintln!("Failed to stamp turn metrics for agent {agent_id}: {error}");
            return None;
        }
    };
    // This updates the existing position. Assistant stream events are deltas:
    // resending the projected text would print the reply twice in streaming clients.
    let mut item: AgentTimelineItem = serde_json::from_value(row.row.item.clone()).ok()?;
    if let AgentTimelineItem::AssistantMessage { text, .. } = &mut item {
        text.clear();
    }
    Some((
        AgentStreamPayload {
            subscription_id: None,
            agent_id: agent_id.to_owned(),
            event: AgentStreamEvent::Timeline {
                provider: row.row.provider.clone().unwrap_or_else(|| provider.clone()),
                item: Box::new(item),
                turn_id: row.row.turn_id.clone(),
                turn_metrics: metrics.clone(),
            },
            timestamp: row.row.timestamp.clone(),
            seq: Some(u64::try_from(row.seq_end).ok()?),
            epoch: Some(epoch),
        },
        count,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_fallback_preserves_reported_metrics_and_bounds_provider_text() {
        let mut metrics = vec![AgentMetric {
            label: "Custom".into(),
            value: "😀".repeat(200),
            tone: Some(paseo_protocol::AgentMetricTone::Ok),
        }];
        sanitize(&mut metrics, Some("runtime"));
        assert_eq!(metrics[0].label, "Model");
        assert_eq!(metrics[0].value, "runtime");
        assert_eq!(metrics[1].value, "😀".repeat(128));
        assert_eq!(metrics[1].tone, Some(paseo_protocol::AgentMetricTone::Ok));
        metrics[0].label = "MODEL".into();
        sanitize(&mut metrics, Some("config"));
        assert_eq!(metrics.len(), 2);
        assert_eq!(metrics[0].value, "runtime");
    }
}
