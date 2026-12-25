//! Rows that plugins draw in place of the built-in ones, driven through Rune and a local
//! bridge channel.

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::sync::mpsc::{Receiver, channel};

use paseo_plugin_ui::{TimelineTransformerContribution, TransformedTimelineItem};
use rune::{Env, Runtime};
use serde_json::{Value, json};

use crate::bridge::BridgeCommand;
use crate::state::State;
use crate::timeline::{
    Compaction, CompactionTrigger, NoticeLevel, Slot, StreamItem, TimelineEntry, TimelineKind,
    TimelineMarker, TimelinePosition,
};
use crate::timeline_transform::{Replacements, TransformRequest, TransformedRows};

const AGENT: &str = "agent-claude";
const PLUGIN: &str = "cards";

fn row(seq: u64, kind: TimelineKind, body: &str) -> TimelineEntry {
    TimelineEntry {
        id: format!("row-{seq}"),
        kind,
        body: body.into(),
        message_id: Some(format!("m{seq}")),
        position: Some(Box::new(TimelinePosition {
            epoch: "e".into(),
            seq,
            seq_end: seq,
            covers: Vec::new(),
        })),
        ..Default::default()
    }
}

fn transformer(key: &str, item_type: &str) -> TimelineTransformerContribution {
    TimelineTransformerContribution {
        key: key.into(),
        item_type: item_type.into(),
    }
}

fn requests(rx: &Receiver<BridgeCommand>) -> Vec<TransformRequest> {
    rx.try_iter()
        .filter_map(|command| match command {
            BridgeCommand::TransformTimeline(request) => Some(*request),
            _ => None,
        })
        .collect()
}

/// Every text becomes a card with that text, besides "keep" and "hide".
fn answer(request: TransformRequest, seen: &RefCell<Vec<Value>>) -> TransformedRows {
    let plugins = [(PLUGIN, vec![transformer("1", "assistant_message")])];
    TransformedRows::new(request, plugins.into_iter(), |_, items| {
        items
            .into_iter()
            .map(|input| {
                seen.borrow_mut()
                    .push(json!([input.item["text"], input.streaming]));
                match input.item["text"].as_str().unwrap() {
                    "keep" => None,
                    "hide" => Some(Vec::new()),
                    text => Some(vec![TransformedTimelineItem {
                        id: None,
                        kind: "card".into(),
                        version: 1.into(),
                        data: text.into(),
                    }]),
                }
            })
            .collect()
    })
}

#[test]
fn replaced_rows_follow_the_plugins_answers() {
    let mut state = State::default();
    crate::scenes::live_plugin_panel_scene(&mut state);
    let plugin = &mut state.plugin_runtime_snapshots[0];
    plugin.plugin_id = PLUGIN.into();
    plugin.timeline_transformers = vec![transformer("1", "assistant_message")];
    let agent = state.agent_by_id_mut(AGENT).unwrap();
    agent.timeline = vec![
        row(1, TimelineKind::User, "prompt"),
        row(2, TimelineKind::Assistant, "show"),
        row(3, TimelineKind::Assistant, "hide"),
        row(4, TimelineKind::Assistant, "keep"),
    ];
    let (tx, rx) = channel();
    state.bridge_commands = Some(tx);
    let mut rt = Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0));
    let frame = |rt: &mut Runtime<State>| {
        rt.invalidate();
        rt.frame(0.1);
        rt.frame(0.1);
    };
    frame(&mut rt);
    rt.click(&format!("tab-{AGENT}"));
    frame(&mut rt);
    let shown = |rt: &Runtime<State>, id: &str| rt.find(&format!("stream-{id}")).is_some();
    let card = json!([PLUGIN, "row-2", "row-2/0"]).to_string();
    let seen = RefCell::default();

    let mut sent = requests(&rx);
    assert_eq!(sent.len(), 1, "{sent:?}");
    assert!(shown(&rt, "row-2") && shown(&rt, "row-3") && shown(&rt, "row-4"));
    let rows = answer(sent.remove(0), &seen);
    let late = rows.clone();
    rt.state.timeline_transforms.get_mut().apply(rows);
    frame(&mut rt);
    assert_eq!(
        seen.take(),
        [
            json!(["show", false]),
            json!(["hide", false]),
            json!(["keep", false])
        ]
    );
    assert!(shown(&rt, &card) && shown(&rt, "row-1") && shown(&rt, "row-4"));
    assert!(!shown(&rt, "row-2") && !shown(&rt, "row-3"));
    assert!(requests(&rx).is_empty());

    // A changed row keeps its card, and is sent again once per answer.
    for text in ["show 2", "show 3"] {
        let agent = rt.state.agent_by_id_mut(AGENT).unwrap();
        agent.timeline[1].body = text.into();
        agent.timeline[1].position.as_mut().unwrap().seq_end += 10;
        frame(&mut rt);
        assert!(shown(&rt, &card));
    }
    let mut sent = requests(&rx);
    assert_eq!(sent.len(), 1, "{sent:?}");
    let rows = answer(sent.remove(0), &seen);
    rt.state.timeline_transforms.get_mut().apply(rows);
    frame(&mut rt);
    let rows = answer(requests(&rx).remove(0), &seen);
    rt.state.timeline_transforms.get_mut().apply(rows);
    frame(&mut rt);
    assert_eq!(
        seen.take(),
        [json!(["show 2", false]), json!(["show 3", false])]
    );
    assert!(shown(&rt, &card) && requests(&rx).is_empty());

    // Another language asks for every row again.
    let lang = match rt.state.settings.lang() {
        crate::i18n::Lang::En => "ja",
        crate::i18n::Lang::Ja => "en",
    };
    crate::state::update_settings(&mut rt.state, |settings| settings.set_language(lang));
    frame(&mut rt);
    assert!(shown(&rt, &card));
    let rows = answer(requests(&rx).remove(0), &seen);
    rt.state.timeline_transforms.get_mut().apply(rows);
    assert_eq!(seen.take().len(), 3);

    // Nothing of a plugin that went away stays, also not from its late answers.
    rt.state.plugin_runtime_snapshots[0]
        .timeline_transformers
        .clear();
    frame(&mut rt);
    rt.state.timeline_transforms.get_mut().apply(late);
    frame(&mut rt);
    assert!(shown(&rt, "row-2") && shown(&rt, "row-3") && !shown(&rt, &card));
}

#[test]
fn a_folded_turn_keeps_its_last_reply_that_shows() {
    let rows = [
        row(1, TimelineKind::User, "question"),
        row(2, TimelineKind::Assistant, "progress"),
        row(3, TimelineKind::Assistant, "answer"),
        row(4, TimelineKind::Assistant, "done"),
    ];
    let folded = |replaced| {
        let mode = crate::preferences::TurnDisplayMode::CollapseTurns;
        crate::timeline::present_slots(&rows, &replaced, &[], false, false, mode, &BTreeSet::new())
            .iter()
            .find_map(|slot| match slot {
                Slot::Summary { folded, .. } => Some(folded.clone()),
                _ => None,
            })
    };
    assert_eq!(folded(Replacements::new()), Some(1..3));
    let hidden = Replacements::from([("row-4".to_owned(), [].into())]);
    assert_eq!(folded(hidden), Some(1..2));
    let card = Replacements::from([("row-4".to_owned(), [Default::default()].into())]);
    assert_eq!(folded(card), Some(1..3));
}

#[test]
fn a_hidden_row_does_not_split_the_run_of_calls_around_it() {
    let rows = [
        row(1, TimelineKind::User, "question"),
        row(2, TimelineKind::Reasoning, "a"),
        row(3, TimelineKind::Reasoning, "b"),
        row(4, TimelineKind::Reasoning, "c"),
        row(5, TimelineKind::Reasoning, "d"),
        row(6, TimelineKind::Assistant, "answer"),
    ];
    let runs = |hidden: &[&str]| -> Vec<Vec<String>> {
        let hidden = hidden.iter().map(|id| ((*id).to_owned(), [].into()));
        let hidden: Replacements = hidden.collect();
        let mode = crate::preferences::TurnDisplayMode::CollapseToolCalls;
        let slots = crate::timeline::present_slots(
            &rows,
            &hidden,
            &[],
            false,
            false,
            mode,
            &BTreeSet::new(),
        );
        let runs = slots.iter().filter_map(|slot| match slot.item(&rows) {
            Some(StreamItem::Work { run, .. }) => {
                Some(run.iter().map(|row| row.body.clone()).collect())
            }
            _ => None,
        });
        runs.collect()
    };
    assert_eq!(runs(&[]), [["a", "b", "c", "d"]]);
    assert_eq!(runs(&["row-3"]), [["a", "c", "d"]]);
    assert_eq!(runs(&["row-2", "row-5"]), [["b", "c"]]);
    assert!(runs(&["row-2", "row-3", "row-4", "row-5"]).is_empty());
}

#[test]
fn a_reply_keeps_streaming_past_a_prompt_that_steers_it() {
    let turn = |id: &str, row: TimelineEntry| TimelineEntry {
        turn_id: Some(id.into()),
        ..row
    };
    let mut state = State::default();
    crate::scenes::live_plugin_panel_scene(&mut state);
    state.plugin_runtime_snapshots[0].timeline_transformers =
        vec![transformer("1", "assistant_message")];
    let (tx, rx) = channel();
    state.bridge_commands = Some(tx);
    for (last, streaming) in [("a", true), ("b", false)] {
        let rows = [
            turn("a", row(1, TimelineKind::User, "prompt")),
            turn("a", row(2, TimelineKind::Assistant, "keep")),
            turn(last, row(3, TimelineKind::User, "more")),
        ];
        crate::timeline_transform::sync(&state, "", last, &rows, true);
        let seen = RefCell::default();
        answer(requests(&rx).remove(0), &seen);
        assert_eq!(seen.take(), [json!(["keep", streaming])]);
    }
}

#[test]
fn plugins_read_rows_as_the_items_they_came_from() {
    let mut error = row(1, TimelineKind::System, "broke");
    error.notice = Some(NoticeLevel::Error);
    let mut notified = error.clone();
    notified.id = "row-6".into();
    notified.notified = true;
    let call = json!({"type": "tool_call", "callId": "c", "name": "agent_message", "agentMessage": {"text": "Ready"}});
    let mut delivered = row(7, TimelineKind::User, "Ready");
    delivered.delivery = Some(call.clone().into());
    let mut warning = row(5, TimelineKind::System, "broke");
    warning.notice = Some(NoticeLevel::Warning);
    let mut compaction = row(2, TimelineKind::System, "");
    compaction.marker = Some(TimelineMarker::Compaction(Compaction {
        loading: false,
        trigger: Some(CompactionTrigger::Auto),
        pre_tokens: Some(1200),
    }));
    let mut prompt = row(3, TimelineKind::User, "hello");
    prompt.client_message_id = Some("c".into());
    let rows = [
        error,
        warning,
        compaction,
        prompt,
        row(4, TimelineKind::Reasoning, "hm"),
        notified,
        delivered,
    ];
    let types = [
        "tool_call",
        "error",
        "notification",
        "compaction",
        "user_message",
        "reasoning",
    ];
    let mut state = State::default();
    crate::scenes::live_plugin_panel_scene(&mut state);
    let transformers = types.map(|kind| transformer(kind, kind)).to_vec();
    state.plugin_runtime_snapshots[0].timeline_transformers = transformers.clone();
    let (tx, rx) = channel();
    state.bridge_commands = Some(tx);
    crate::timeline_transform::sync(&state, "", "any", &rows, false);
    let seen = RefCell::new(Vec::new());
    let plugins = [(PLUGIN, transformers)];
    TransformedRows::new(requests(&rx).remove(0), plugins.into_iter(), |_, items| {
        seen.borrow_mut()
            .extend(items.into_iter().map(|input| input.item));
        Vec::new()
    });
    assert_eq!(
        seen.take(),
        [
            json!({"type": "error", "message": "broke"}),
            json!({"type": "notification", "level": "warning", "message": "broke"}),
            json!({"type": "compaction", "status": "completed", "trigger": "auto", "preTokens": 1200}),
            json!({"type": "user_message", "text": "hello", "messageId": "m3", "clientMessageId": "c"}),
            json!({"type": "reasoning", "text": "hm"}),
            json!({"type": "notification", "level": "error", "message": "broke"}),
            call,
        ]
    );
}
