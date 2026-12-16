//! Keep the whole prompt laid out for measurement, selection and resizing. Only
//! its viewport is capped, leaving the disclosure and trailing actions in flow.
use super::{El, State, Theme, col, el, row, text, toggle_timeline_row, type_scale};
use crate::i18n::tr;

const PREVIEW_HEIGHT: f32 = 240.0;

// Remount only when a measurement input changes. The stationary scroll viewport
// handles resizes, so moving rows never enqueue layout reports.
pub(super) fn content_key(entry: &super::TimelineEntry) -> String {
    format!(
        "prompt-body-{}-{}-{}-{}-{:?}",
        entry.id,
        super::body_digest(&entry.body),
        entry.images.len(),
        type_scale::content().size,
        super::metrics::content_max_width()
    )
}

pub(super) fn measure(tx: &mut rune::Tx, id: &str, key: &str) {
    let id = id.to_owned();
    tx.read_layout(key, move |state: &mut State, rect, tx| {
        let height = rect.map_or(0.0, |r| r[3]);
        if height <= 0.0 || (height > PREVIEW_HEIGHT) == state.overflowing_prompts.contains(&id) {
            tx.live_only();
        } else if height > PREVIEW_HEIGHT {
            state.overflowing_prompts.insert(id);
        } else {
            state.overflowing_prompts.remove(&id);
        }
    });
}

pub(super) fn append(
    bubble: &mut El,
    content: El,
    state: &State,
    id: &str,
    body_key: String,
    t: &Theme,
) {
    let id = id.to_owned();
    let key = format!("prompt-{id}");
    let expanded = state.timeline_expanded.contains(&key);
    let overflowing = state.overflowing_prompts.contains(&id);
    let content = content
        .key(body_key.clone())
        .on_mount(move |_: &mut State, tx| {
            tx.live_only();
            measure(tx, &id, &body_key);
        });
    let mut preview = col().key(format!("{key}-preview")).child(content);
    if !expanded && overflowing {
        // Fade into the bubble's surface3 without intercepting pointer input.
        preview = preview
            .max_h(PREVIEW_HEIGHT)
            .clip_fade_linear(0.0, 0.0, 0.0, 48.0);
    }
    bubble.push_child(preview);
    if overflowing {
        let lang = state.settings.lang();
        let label = if expanded {
            tr(lang, "折りたたむ")
        } else {
            tr(lang, "もっと見る")
        };
        let trigger = format!("{key}-toggle");
        let button = el()
            .key(trigger.clone())
            .label(label)
            .role("button")
            .expanded(expanded)
            .focusable(true)
            .radius(6.0)
            .py(4.0)
            .hover_fill(t.interaction_highlight)
            .child(text(label).font(type_scale::sm()).color(t.foreground))
            .on_press_tx(move |state: &mut State, tx| {
                tx.keep_on_screen(trigger.clone());
                toggle_timeline_row(state, &key);
            });
        bubble.push_child(row().mt(if expanded { 8.0 } else { 0.0 }).child(button));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::timeline::{TimelineEntry, TimelineKind};
    use rune::{Env, Runtime};

    #[test]
    fn remeasures_replaced_content_and_viewport_width() {
        let mut state = State::default();
        let agent = state.agent_mut("ws-paseo", "agent-claude").expect("agent");
        agent.timeline = vec![TimelineEntry {
            id: "wrap".into(),
            kind: TimelineKind::User,
            body: "line\n".repeat(15),
            ..Default::default()
        }];
        let mut rt = Runtime::new(state, crate::view, (1280.0, 1000.0), Env::new(true, 1.0));
        let check = |rt: &mut Runtime<State>, expected| {
            rt.frame(0.0);
            rt.settle_all();
            rt.frame(0.0);
            assert_eq!(rt.find("prompt-wrap-toggle").is_some(), expected);
        };
        check(&mut rt, true);
        rt.update(|state, _| {
            state
                .agent_mut("ws-paseo", "agent-claude")
                .unwrap()
                .timeline[0]
                .body = "word ".repeat(110);
        });
        check(&mut rt, false);
        rt.set_viewport((600.0, 1000.0), 1.0);
        check(&mut rt, true);
        rt.set_viewport((1280.0, 1000.0), 1.0);
        check(&mut rt, false);
    }

    #[test]
    fn measured_prompt_clips_only_overflow_and_toggles_independently() {
        let mut state = State::default();
        let agent = state.agent_mut("ws-paseo", "agent-claude").expect("agent");
        agent.timeline = [("short", 1), ("first", 15), ("second", 15)]
            .into_iter()
            .map(|(id, lines)| TimelineEntry {
                id: id.to_owned(),
                kind: TimelineKind::User,
                body: "line\n".repeat(lines),
                ..Default::default()
            })
            .collect();
        let mut rt = Runtime::new(state, crate::view, (1280.0, 1000.0), Env::new(true, 1.0));
        rt.frame(0.0);
        rt.settle_all();
        rt.frame(0.0);
        assert!(rt.find("prompt-short-toggle").is_none());
        let height = |rt: &Runtime<State>, key| rt.presented(key).expect("viewport").0[3];
        assert_eq!(height(&rt, "prompt-second-preview"), PREVIEW_HEIGHT);
        rt.click("prompt-second-toggle");
        rt.settle_all();
        rt.frame(0.0);
        assert!(height(&rt, "prompt-second-preview") > PREVIEW_HEIGHT);
        assert_eq!(height(&rt, "prompt-first-preview"), PREVIEW_HEIGHT);
        rt.click("prompt-second-toggle");
        rt.settle_all();
        rt.frame(0.0);
        assert_eq!(height(&rt, "prompt-second-preview"), PREVIEW_HEIGHT);
    }
}
