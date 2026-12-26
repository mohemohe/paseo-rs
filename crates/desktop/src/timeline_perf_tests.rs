//! A long-running task's timeline: what a frame costs must follow the visible rows only.

use rune::{Env, Runtime};

use crate::state::State;
use crate::timeline::{
    TimelineEntry, TimelineKind, TimelinePosition, ToolCallView, ToolKind, ToolStatus,
};

const REPLY: &str = "`src/query/filter.rs` を確認しました。\n\n- **条件** を正規化します\n- テストを `cargo test` で実行します\n\n```rust\nfn main() {\n    println!(\"ok\");\n}\n```\n";

fn long_row(seq: u64, turn: u64) -> TimelineEntry {
    let mut row = TimelineEntry {
        id: format!("agent-epoch-{seq}"),
        position: Some(Box::new(TimelinePosition {
            epoch: "epoch".into(),
            seq,
            seq_end: seq,
            covers: Vec::new(),
        })),
        turn_id: Some(format!("turn-{turn}")),
        timestamp: Some("2026-12-24T03:00:00.000Z".into()),
        ..TimelineEntry::default()
    };
    match seq % 4 {
        1 => {
            row.kind = TimelineKind::Assistant;
            row.message_id = Some(format!("message-{seq}"));
            row.body = format!("{seq} 件目。{REPLY}");
        }
        _ => {
            row.kind = TimelineKind::Tool;
            row.body = "completed".into();
            row.tool = Some(Box::new(ToolCallView {
                call_id: format!("call-{seq}"),
                name: "Bash".into(),
                kind: ToolKind::Shell,
                status: ToolStatus::Completed,
                display_name: "Shell".into(),
                summary: Some(format!("cargo test -p krate-{seq}")),
                detail: Some("line of output\n".repeat(40)),
                error: None,
                file_path: None,
                unknown: None,
                icon: None,
            }));
        }
    }
    row
}

fn long_timeline(rows: u64) -> Vec<TimelineEntry> {
    let mut timeline = vec![TimelineEntry {
        id: "prompt".into(),
        kind: TimelineKind::User,
        body: "すべての issue を処理してください".into(),
        turn_id: Some("turn-1".into()),
        ..TimelineEntry::default()
    }];
    timeline.extend((1..rows).map(|seq| long_row(seq, 1)));
    timeline
}

fn long_runtime(rows: u64) -> Runtime<State> {
    let mut state = State::default();
    let (workspace, agent) = (
        state.selected_workspace.clone(),
        state.selected_agent.clone(),
    );
    state.live_mode = true;
    state.timeline_pages.entry(agent.clone()).or_default();
    let agent = state.agent_mut(&workspace, &agent).unwrap();
    agent.timeline = long_timeline(rows);
    Runtime::new(state, crate::view, (1280.0, 800.0), Env::new(true, 1.0))
}

fn mounted(rt: &Runtime<State>) -> Vec<(String, [f32; 4])> {
    rt.elements()
        .iter()
        .filter_map(|el| {
            let row = el.path.rsplit_once("/timeline-rows/")?.1;
            (!row.contains('/')).then(|| (row.to_owned(), el.rect))
        })
        .collect()
}

/// The rows drawn inside the timeline's viewport, from the top.
fn visible(rt: &Runtime<State>) -> Vec<String> {
    let viewport = rt
        .elements()
        .into_iter()
        .find(|el| el.path.ends_with("/timeline-scroll"))
        .expect("timeline viewport")
        .rect;
    mounted(rt)
        .into_iter()
        .filter(|(_, [_, y, _, h])| y + h > viewport[1] && *y < viewport[1] + viewport[3])
        .map(|(key, _)| key)
        .collect()
}

fn with_timeline(rt: &mut Runtime<State>, change: impl FnOnce(&mut Vec<TimelineEntry>)) {
    rt.update(|state, _| {
        let (workspace, agent) = (
            state.selected_workspace.clone(),
            state.selected_agent.clone(),
        );
        change(&mut state.agent_mut(&workspace, &agent).unwrap().timeline);
    });
    rt.frame(1.0 / 60.0);
}

#[test]
fn a_long_timeline_builds_only_the_rows_near_the_viewport() {
    let counts = [400, 4000].map(|rows| {
        let mut rt = long_runtime(rows);
        rt.frame(0.0);
        rt.frame(1.0 / 60.0);
        assert!(
            visible(&rt)
                .iter()
                .any(|key| key.ends_with(&format!("-{}", rows - 1))
                    || key.starts_with("stream-turn-footer"))
        );
        mounted(&rt).len()
    });
    assert_eq!(counts[0], counts[1]);
    assert!(counts[1] < 60, "{} rows", counts[1]);
}

#[test]
fn a_long_timeline_follows_its_tail_and_returns_to_it() {
    let mut rt = long_runtime(1000);
    rt.frame(0.0);
    rt.frame(1.0 / 60.0);
    with_timeline(&mut rt, |rows| {
        rows.push(TimelineEntry {
            id: "tail".into(),
            ..long_row(1001, 1)
        });
    });
    assert!(
        visible(&rt).contains(&"stream-tail".to_owned()),
        "{:?}",
        visible(&rt)
    );

    rt.update(|_, tx| tx.scroll_to_instant("timeline-scroll", 0.0, 0.0));
    rt.frame(1.0 / 60.0);
    assert_eq!(visible(&rt)[0], "stream-prompt");
    let y = |rt: &Runtime<State>| mounted(rt).into_iter().map(|(_, [_, y, ..])| y).next();
    let top = y(&rt);
    // Rows arriving at the tail leave the reader where they are.
    with_timeline(&mut rt, |rows| rows.push(long_row(1005, 1)));
    assert_eq!((visible(&rt)[0].as_str(), y(&rt)), ("stream-prompt", top));

    rt.update(|_, tx| tx.scroll_to_bottom("timeline-scroll"));
    for _ in 0..90 {
        rt.frame(1.0 / 60.0);
    }
    assert!(
        visible(&rt).contains(&"stream-agent-epoch-1005".to_owned()),
        "{:?}",
        visible(&rt)
    );
}

#[test]
fn paging_older_rows_into_a_long_timeline_holds_the_reader() {
    let mut rt = long_runtime(1000);
    with_timeline(&mut rt, |rows| {
        *rows = (1001..2001).map(|seq| long_row(seq, 1)).collect()
    });
    rt.update(|_, tx| tx.scroll_to_instant("timeline-scroll", 0.0, 50.0));
    rt.frame(1.0 / 60.0);
    let first = visible(&rt)[0].clone();
    let agent = rt.state.selected_agent.clone();
    assert_eq!(
        rt.state.timeline_pages[&agent].first_row.as_ref(),
        Some(&first)
    );
    let at = |rt: &Runtime<State>| {
        mounted(rt)
            .into_iter()
            .find(|(key, _)| *key == first)
            .map(|(_, rect)| rect[1])
    };
    let before = at(&rt).expect("the first row");
    let key = first.clone();
    rt.update(|state, tx| {
        tx.keep_on_screen(key);
        let older = (961..1001).map(|seq| long_row(seq, 1)).collect();
        state.merge_live_agent_history(&agent, older, true);
    });
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
        let now = at(&rt).expect("still mounted");
        assert!((now - before).abs() < 1.0, "{now} vs {before}");
    }
}

#[test]
fn an_opened_run_of_thousands_of_calls_builds_the_ones_in_sight() {
    let mut rt = long_runtime(10);
    rt.state.settings.turn_display_mode = crate::preferences::TurnDisplayMode::CollapseToolCalls;
    with_timeline(&mut rt, |rows| {
        rows.extend((11..3000).map(|seq| TimelineEntry {
            id: format!("call-{seq}"),
            ..long_row(seq * 4, 1)
        }));
    });
    let header = rt
        .elements()
        .iter()
        .rev()
        .find_map(|el| {
            el.path
                .rsplit('/')
                .next()
                .filter(|key| key.starts_with("work-") && key.ends_with("-toggle"))
                .map(str::to_owned)
        })
        .expect("the run's summary");
    rt.click(&header);
    for _ in 0..30 {
        rt.frame(1.0 / 60.0);
    }
    let calls = rt
        .elements()
        .iter()
        .filter(|el| {
            el.path
                .rsplit('/')
                .next()
                .is_some_and(|key| key.starts_with("timeline-entry-call-"))
        })
        .count();
    assert!((5..120).contains(&calls), "{calls} calls");
    // The run opens at its newest call.
    assert!(rt.find("timeline-entry-call-2999").is_some());
}
