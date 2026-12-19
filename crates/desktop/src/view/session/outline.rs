//! The prompt rail lives in the left gutter of the parent timeline.
use std::collections::HashMap;

use paseo_protocol::AgentTimelinePrompt;
use rune::{Color, Curve, Easing, El, Spring, Tx, col, el, row, text};

use super::{
    AgentSession, SENT_ATTACHMENT, State, StreamItem, Theme, TimelineEntry, TimelineKind, metrics,
    type_scale,
};

const MIN_PANE: f32 = 918.0;
use super::TIMELINE_PADDING as PANE_PADDING;
const RAIL: f32 = 36.0;
const RAIL_LEFT: f32 = 8.0;
const SLOT: f32 = 8.0;
const DURATION: f32 = 0.14;

#[derive(Default)]
pub(crate) struct Outline {
    pub size: [f32; 2],
    pub hovered: Option<usize>,
    focused: Option<usize>,
    reading_changed: bool,
    top: f32,
    // Window coordinates, like the viewport's top. Ignore rows since evicted by
    // resolving the reading position against the currently mounted timeline.
    prompt_tops: HashMap<String, f32>,
}

#[derive(Debug, PartialEq, Eq)]
enum Target {
    Seq(u64),
    Local(String),
}

struct Prompt {
    target: Target,
    preview: String,
}

fn local_target(entry: &TimelineEntry) -> Target {
    match &entry.position {
        Some(pos) => Target::Seq(pos.seq),
        None => Target::Local(entry.id.clone()),
    }
}

fn local_preview(body: &str) -> String {
    // The daemon caps the collapsed preview at 120 UTF-16 code units.
    // Stop reading once the preview is full, even for pasted logs.
    let mut units = Vec::new();
    for word in body.split_whitespace() {
        if !units.is_empty() {
            units.push(u16::from(b' '));
        }
        units.extend(word.encode_utf16().take(121 - units.len()));
        if units.len() > 120 {
            units.truncate(119);
            units.push(0x2026);
            break;
        }
    }
    if units.is_empty() {
        SENT_ATTACHMENT.into()
    } else {
        String::from_utf16_lossy(&units)
    }
}

/// Merge the ordered index with prompts sent since the last refresh. With an
/// unsupported daemon the index is empty, including for unsequenced histories.
fn prompts(index: &[AgentTimelinePrompt], rows: &[TimelineEntry]) -> Vec<Prompt> {
    let mut prompts = Vec::with_capacity(index.len());
    let mut indexed = index
        .iter()
        .map(|p| Prompt {
            target: Target::Seq(p.seq),
            preview: p.preview.clone(),
        })
        .peekable();
    for entry in rows.iter().filter(|row| row.kind == TimelineKind::User) {
        let target = local_target(entry);
        if let Target::Seq(seq) = target {
            while let Some(p) = indexed.next_if(|p| matches!(p.target, Target::Seq(n) if n < seq)) {
                prompts.push(p);
            }
            if let Some(p) = indexed.next_if(|p| p.target == target) {
                prompts.push(p);
                continue;
            }
        }
        prompts.push(Prompt {
            target,
            preview: local_preview(&entry.body),
        });
    }
    prompts.extend(indexed);
    prompts
}

impl Outline {
    /// A history reset leaves the same viewport mounted. Rune will only
    /// publish its geometry again when the pane moves or changes size.
    pub(crate) fn reset(&mut self) {
        self.hovered = None;
        self.focused = None;
        self.prompt_tops.clear();
    }

    pub(crate) fn poll(&mut self) -> bool {
        std::mem::take(&mut self.reading_changed)
    }

    fn active(&self, rows: &[TimelineEntry], prompts: &[Prompt]) -> Option<usize> {
        if let Some(entry) = rows.iter().rev().find(|entry| {
            entry.kind == TimelineKind::User
                && self
                    .prompt_tops
                    .get(&entry.id)
                    .is_some_and(|&y| y <= self.top)
        }) {
            let target = local_target(entry);
            return prompts.iter().position(|p| p.target == target);
        }
        // A bounded tail can begin inside a turn. Its prompt may be indexed
        // without being mounted. At the very top count the first row itself.
        let first = rows.first()?;
        if first.kind == TimelineKind::User {
            let target = local_target(first);
            return prompts.iter().position(|p| p.target == target);
        }
        let seq = first.position.as_ref()?.seq;
        prompts
            .iter()
            .rposition(|p| matches!(p.target, Target::Seq(n) if n <= seq))
    }
}

pub(super) fn track(element: El, state: &State, agent: &AgentSession, item: &StreamItem<'_>) -> El {
    let StreamItem::User(entry) = item else {
        return element;
    };
    if !state.settings.chat_outline_enabled
        || state
            .timeline_pages
            .get(&agent.id)
            .is_none_or(|page| page.outline.size[0] < MIN_PANE)
    {
        return element;
    }
    let agent_id = agent.id.clone();
    let id = entry.id.clone();
    element.on_layout_tx(move |state: &mut State, [_, y, _, _], tx| {
        let Some(page) = state.timeline_pages.get_mut(&agent_id) else {
            return;
        };
        let outline = &mut page.outline;
        let top = outline.top;
        // Coalesce crossings from a long jump into one update in the poll hook.
        let previous = outline
            .prompt_tops
            .entry(id.clone())
            .or_insert(f32::INFINITY);
        let crossed = (*previous <= top) != (y <= top);
        *previous = y;
        if state.live_mode {
            if crossed && !outline.reading_changed {
                outline.reading_changed = true;
                tx.wake_after(std::time::Duration::ZERO);
            }
            tx.live_only();
        } else if !crossed {
            tx.live_only();
        }
    })
}

fn visible_prompts(
    enabled: bool,
    pane_width: f32,
    index: &[AgentTimelinePrompt],
    rows: &[TimelineEntry],
) -> Option<Vec<Prompt>> {
    (enabled && pane_width >= MIN_PANE)
        .then(|| prompts(index, rows))
        .filter(|prompts| prompts.len() >= 2)
}

/// The left gutter the rail takes and the matching right one, as padding inside the timeline's
/// scroll viewport so its scroll bar stays at the pane's edge; `None` while the rail is hidden.
pub(super) fn insets(state: &State, agent: &AgentSession) -> Option<[f32; 2]> {
    let page = state.timeline_pages.get(&agent.id)?;
    let [width, _] = page.outline.size;
    visible_prompts(
        state.settings.chat_outline_enabled,
        width,
        &page.prompts,
        &agent.timeline,
    )?;
    // Match the left gutter on the right while the capped column fits. Wide
    // and uncapped columns must leave the rail free of text and click targets.
    let left = RAIL_LEFT + RAIL;
    let right = metrics::content_max_width().map_or(0.0, |max| {
        (width - 2.0 * PANE_PADDING - left - max).clamp(0.0, left)
    });
    Some([left, right])
}

pub(super) fn attach(viewport: El, state: &State, agent: &AgentSession, t: &Theme) -> El {
    let Some(page) = state.timeline_pages.get(&agent.id) else {
        return viewport;
    };
    let agent_id = agent.id.clone();
    let mut viewport = viewport.on_layout(move |state: &mut State, [_, y, width, height]| {
        if let Some(page) = state.timeline_pages.get_mut(&agent_id) {
            page.outline.size = [width, height];
            page.outline.top = y;
        }
    });
    let outline = &page.outline;
    let [width, height] = outline.size;
    let Some(prompts) = visible_prompts(
        state.settings.chat_outline_enabled,
        width,
        &page.prompts,
        &agent.timeline,
    ) else {
        return viewport;
    };
    let active = outline.active(&agent.timeline, &prompts);
    let attention = outline.hovered.or(outline.focused);
    let count = prompts.len();
    let inset = height * 0.1;
    let slot = SLOT.min((height - 2.0 * inset) / count as f32);
    let mut rail = col()
        .key("chat-outline-rail")
        .role("tablist")
        .label(crate::i18n::tr(
            state.settings.lang(),
            "チャットのアウトライン",
        ))
        .pin(Some(RAIL_LEFT), Some(inset), None, Some(inset))
        .w(RAIL)
        .justify_center();
    for (index, prompt) in prompts.into_iter().enumerate() {
        let selected = active == Some(index);
        let focused = attention == Some(index);
        let key = match &prompt.target {
            Target::Seq(seq) => format!("chat-outline-tick-{seq}"),
            Target::Local(id) => format!("chat-outline-tick-local-{id}"),
        };
        let changed = |hover: bool| {
            let agent_id = agent.id.clone();
            move |state: &mut State, on: bool, tx: &mut Tx| {
                let Some(page) = state.timeline_pages.get_mut(&agent_id) else {
                    return;
                };
                let current = if hover {
                    &mut page.outline.hovered
                } else {
                    &mut page.outline.focused
                };
                if on {
                    *current = Some(index);
                } else if *current == Some(index) {
                    *current = None;
                }
                tx.animated();
                tx.color_motion(Spring::new(DURATION, 0.0));
            }
        };
        let mut tick = row()
            .key(key)
            .role("tab")
            .label(format!("{} of {count}: {}", index + 1, prompt.preview))
            .checked(selected)
            .focusable(true)
            .size(RAIL, slot)
            .pl(4.0)
            .center_y()
            .on_hover_change(changed(true))
            .on_focus_change(changed(false))
            .on_press_tx(move |state: &mut State, tx| {
                if let Some(page) = state.timeline_pages.get_mut(&state.selected_agent) {
                    page.outline.focused = None;
                }
                match &prompt.target {
                    Target::Seq(seq) => state.reveal_timeline_seq(*seq, tx),
                    Target::Local(id) => state.reveal_timeline_entry(id, tx),
                }
            })
            .child(mark(index, attention, selected, t));
        if focused {
            tick.push_child(
                col()
                    .key("chat-outline-preview")
                    .a11y_hidden()
                    .absolute(RAIL + 4.0, slot / 2.0 - 24.0)
                    .size(260.0, 48.0)
                    .justify_center()
                    .px(12.0)
                    .radius(12.0)
                    .border(1.0, t.border)
                    .fill(t.surface2)
                    .shadow(2.0, 5.0, Color::BLACK.alpha(0.22))
                    .child(
                        text(prompt.preview)
                            .font(type_scale::sm())
                            .color(t.foreground)
                            .wrap_anywhere()
                            .max_lines(2),
                    ),
            );
        }
        rail.push_child(tick);
    }
    viewport.push_child(rail);
    viewport
}

fn mark(index: usize, attention: Option<usize>, selected: bool, t: &Theme) -> El {
    // Upstream's radius-three raised cosine on integer slot distances.
    let scale = match attention.map(|at| at.abs_diff(index)) {
        Some(0) => 1.0,
        Some(1) => 0.75,
        Some(2) => 0.25,
        _ => 0.0,
    };
    let width = if selected { 18.0 } else { 10.0 };
    let color = if attention == Some(index) {
        t.foreground
    } else if selected {
        t.foreground_extra_muted
    } else {
        // deriveTreeGuide: sidebar contrast 1.35 dark, 1.47 light.
        t.foreground
            .alpha(if t.dark { 28.0 / 255.0 } else { 48.0 / 255.0 })
    };
    el().size(width + scale * (26.0 - width), 2.0 + scale * 2.0)
        .radius(2.0)
        .fill(color)
        .frame_motion(Curve::tween(DURATION, Easing::EASE_OUT))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::TimelinePosition;
    use rune::{Env, Runtime};

    fn row_at(seq: u64, kind: TimelineKind) -> TimelineEntry {
        TimelineEntry {
            id: seq.to_string(),
            body: format!("prompt  {seq}"),
            kind,
            position: Some(Box::new(TimelinePosition {
                epoch: "epoch".into(),
                seq,
                seq_end: seq,
                covers: Vec::new(),
            })),
            ..Default::default()
        }
    }

    #[test]
    fn rail_requires_setting_panel_width_and_two_prompts() {
        let rows = [1, 2].map(|seq| row_at(seq, TimelineKind::User));
        assert!(visible_prompts(true, 918.0, &[], &rows).is_some());
        assert!(visible_prompts(false, 1200.0, &[], &rows).is_none());
        assert!(visible_prompts(true, 917.9, &[], &rows).is_none());
        assert!(visible_prompts(true, 918.0, &[], &rows[..1]).is_none());
    }

    #[test]
    fn reading_position_uses_the_index_even_when_the_first_prompt_is_off_page() {
        let index = [2, 5].map(|seq| AgentTimelinePrompt {
            seq,
            preview: format!("indexed {seq}"),
            timestamp: String::new(),
        });
        let rows = [
            row_at(3, TimelineKind::Assistant),
            row_at(5, TimelineKind::User),
            row_at(9, TimelineKind::User),
        ];
        let prompts = prompts(&index, &rows);
        assert_eq!(prompts.len(), 3);
        assert_eq!(prompts[1].preview, "indexed 5");
        assert_eq!(prompts[2].preview, "prompt 9");
        let mut outline = Outline {
            top: 99.0,
            prompt_tops: HashMap::from([("5".into(), 100.0), ("9".into(), 200.0)]),
            ..Default::default()
        };
        assert_eq!(outline.active(&rows, &prompts), Some(0));
        outline.top = 100.0;
        assert_eq!(outline.active(&rows, &prompts), Some(1));
        outline.top = 250.0;
        assert_eq!(outline.active(&rows, &prompts), Some(2));
        assert_eq!(outline.active(&rows[..2], &prompts), Some(1));
    }

    #[test]
    fn local_prompt_rail_shows_preview_on_hover_and_keyboard_focus() {
        let mut state = State::default();
        let agent_id = state.selected_agent.clone();
        let workspace = state.selected_workspace.clone();
        let agent = state.agent_mut(&workspace, &agent_id).unwrap();
        agent.timeline = vec![row_at(1, TimelineKind::User), row_at(2, TimelineKind::User)];
        agent.timeline[1].position = None;
        state.timeline_pages.entry(agent_id).or_default();
        let mut rt = Runtime::new(state, crate::view, (1440., 800.), Env::new(true, 1.));
        rt.frame(0.);
        rt.frame(0.);
        let (x, y) = rt.find("chat-outline-tick-local-2").expect("second prompt");
        rt.pointer_move(x, y);
        rt.frame(0.);
        assert!(rt.find("chat-outline-preview").is_some());
        rt.pointer_move(0., 0.);
        rt.frame(0.3);
        assert!(rt.find("chat-outline-preview").is_none());
        rt.update(|_, tx| tx.focus("chat-outline-tick-1", true));
        rt.frame(0.);
        assert!(rt.find("chat-outline-preview").is_some());
    }

    #[test]
    fn timeline_scroll_bar_runs_down_the_pane_edge_beside_the_rail() {
        let mut state = State::default();
        let agent_id = state.selected_agent.clone();
        let workspace = state.selected_workspace.clone();
        let agent = state.agent_mut(&workspace, &agent_id).unwrap();
        agent.timeline = (1..=40)
            .map(|seq| row_at(seq, TimelineKind::User))
            .collect();
        state.timeline_pages.entry(agent_id.clone()).or_default();
        let mut rt = Runtime::new(state, crate::view, (1440., 600.), Env::new(true, 1.));
        // Settle the layout springs: the rail shows once the pane width is measured.
        for _ in 0..30 {
            rt.frame(0.1);
        }
        assert!(rt.find("chat-outline-rail").is_some());
        let agent = rt.state.selected_agent().expect("selected agent");
        let [_, gutter] = insets(&rt.state, agent).expect("rail gutters");
        assert!(gutter > 0.0, "the right gutter is padded too");
        let rect = |rt: &Runtime<State>, suffix: &str| {
            rt.elements()
                .into_iter()
                .find(|e| e.path.ends_with(suffix))
                .unwrap_or_else(|| panic!("{suffix}"))
                .rect
        };
        let right = |r: [f32; 4]| r[0] + r[2];
        // The pane's outer edge, past its side padding, as upstream's scroll bar sits.
        let pane = rect(&rt, "/session-pane");
        let scroll = rect(&rt, "/timeline-scroll");
        let bar = rect(&rt, "/timeline-scroll-scroll-area/scroll-bar");
        assert_eq!(right(scroll), right(pane));
        assert_eq!(right(bar), right(pane));
    }
}
