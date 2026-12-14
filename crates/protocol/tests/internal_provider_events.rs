use paseo_protocol::AgentStreamEvent;
use serde_json::json;

#[test]
fn provider_events_round_trip_and_remain_internal() {
    for value in [
        json!({"type":"usage_updated","provider":"claude","turnId":"t","usage":{"inputTokens":1.0}}),
        json!({"type":"mode_changed","provider":"claude","currentModeId":"plan",
            "availableModes":[{"id":"plan","label":"Plan"}]}),
        json!({"type":"provider_subagent_upserted","provider":"claude",
            "subagent":{"id":"s","parentSubagentId":"p","status":"running","toolCallId":"call"}}),
        json!({"type":"provider_subagent_timeline","provider":"claude","subagentId":"s",
            "item":{"type":"reasoning","text":"thinking"}}),
        json!({"type":"background_work_changed","provider":"claude",
            "items":[{"taskId":"b","kind":"shell","canStop":true}]}),
    ] {
        let event: AgentStreamEvent = serde_json::from_value(value.clone()).unwrap();
        assert!(event.is_internal_provider_event());
        assert_eq!(serde_json::to_value(event).unwrap(), value);
    }
    assert!(
        !AgentStreamEvent::TurnStarted {
            provider: "claude".into(),
            turn_id: None,
        }
        .is_internal_provider_event()
    );
}
