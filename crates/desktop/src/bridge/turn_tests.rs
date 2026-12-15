//! Exercise both daemon wire shapes at the boundary where they enter the desktop.
use super::*;
use crate::timeline::StreamItem;
use serde_json::json;

#[test]
fn fork_capabilities_never_widen_an_unsupported_boundary() {
    let cursor = Some(AgentTimelineCursor {
        epoch: "e".into(),
        seq: 42,
    });
    let message = Some("reply".to_owned());
    assert_eq!(
        fork_request(false, true, "r", "a", None, None).unwrap_err(),
        FORK_UNAVAILABLE
    );
    assert_eq!(
        fork_request(true, false, "r", "a", cursor.clone(), None).unwrap_err(),
        FORK_UNAVAILABLE
    );
    for supports_cursor in [true, false] {
        let request = fork_request(
            true,
            supports_cursor,
            "r",
            "a",
            cursor.clone(),
            message.clone(),
        )
        .unwrap();
        let mut expected = json!({
            "type":"agent.fork_context.request", "requestId":"r", "agentId":"a", "boundaryMessageId":"reply"
        });
        if supports_cursor {
            expected["boundaryCursor"] = json!({"epoch":"e","seq":42});
        }
        assert_eq!(serde_json::to_value(request).unwrap(), expected);
    }
    assert_eq!(
        serde_json::to_value(fork_request(true, false, "r", "a", None, None).unwrap()).unwrap(),
        json!({"type":"agent.fork_context.request", "requestId":"r", "agentId":"a"})
    );
}

#[test]
fn projected_history_and_replayed_stream_events_carry_turn_metrics() {
    let subscribe = SubscribeRequest {
        subscription_id: None,
    };
    let mut directory = DirectoryState::new(
        DirectorySubscription::requested("w".into(), &subscribe),
        DirectorySubscription::requested("a".into(), &subscribe),
    );
    let metrics = json!([{"label":"Speed","value":"10/s","tone":"warning"}]);
    let page: FetchAgentTimelineResponsePayload = serde_json::from_value(json!({
        "requestId":"r","agentId":"a","agent":null,"direction":"tail","projection":"projected",
        "epoch":"e","reset":false,"staleCursor":false,"gap":false,
        "window":{"minSeq":1,"maxSeq":5,"nextSeq":6},
        "startCursor":{"epoch":"e","seq":1},"endCursor":{"epoch":"e","seq":5},
        "hasOlder":false,"hasNewer":false,"error":null,
        "entries":[
            {"provider":"claude","timestamp":"2026-12-13T00:01:00Z","turnId":"t",
             "seqStart":1,"seqEnd":2,"sourceSeqRanges":[],"collapsed":["reasoning_merge"],
             "item":{"type":"reasoning","text":"thought"}},
            {"provider":"claude","timestamp":"2026-12-13T00:01:01Z","turnId":"t",
             "seqStart":3,"seqEnd":5,"sourceSeqRanges":[],"collapsed":["assistant_merge"],
             "item":{"type":"assistant_message","text":"answer","messageId":"m"},"turnMetrics":metrics}
        ]
    })).unwrap();
    let history = timeline_page_history(page, TimelineHistory::default());
    let mut rows = history
        .rows
        .into_iter()
        .map(|row| historical_timeline_entry(&mut directory, "a", row))
        .collect::<Vec<_>>();
    assert_eq!(rows[0].kind, TimelineKind::Reasoning);
    assert_eq!(rows[1].position.as_ref().unwrap().seq, 3);
    assert_eq!(
        serde_json::to_value(&rows[1].turn_metrics).unwrap(),
        metrics
    );
    rows[1].turn_metrics.clear();
    let message = serde_json::from_value(json!({"type":"agent_stream","payload":{
        "agentId":"a","timestamp":"2026-12-13T00:01:01Z","epoch":"e","seq":5,
        "event":{"type":"timeline","provider":"claude","turnId":"t","turnMetrics":metrics,
                 "item":{"type":"assistant_message","text":"er","messageId":"m"}}
    }}))
    .unwrap();
    let (events, receiver) = std::sync::mpsc::channel();
    let waker: BridgeWaker = Arc::new(|| {});
    assert!(process_session_message(
        &mut directory,
        &LiveSubscriptions::default(),
        message,
        &events,
        &waker
    ));
    flush_pending_timeline(&mut directory, "a", &events, &waker);
    let BridgeEvent::AgentTimeline { entry, .. } = receiver.try_recv().unwrap() else {
        panic!("timeline");
    };
    timeline::apply_live_row(&mut rows, entry);
    assert_eq!(rows[1].body, "answer");
    let items = timeline::present(&rows, false);
    let Some(StreamItem::Footer(footer)) = items.last() else {
        panic!("footer")
    };
    assert_eq!(footer.boundary_cursor.as_ref().unwrap().seq, 5);
    assert_eq!(footer.boundary_message_id.as_deref(), Some("m"));
    assert_eq!(serde_json::to_value(&footer.metrics).unwrap(), metrics);
}
