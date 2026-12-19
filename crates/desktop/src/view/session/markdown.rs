use super::*;
use std::cell::RefCell;

#[derive(Default)]
struct Controls {
    source: Option<(u64, usize)>,
    math: rune_kit::math::Client,
}

thread_local! {
    static CONTROLS: RefCell<Controls> = RefCell::default();
}

pub(crate) fn math_changed() -> bool {
    CONTROLS.with_borrow(|ui| ui.math.changed())
}

pub(super) fn version(state: &State, reply: u64) -> (Option<u64>, Option<usize>) {
    CONTROLS.with_borrow(|ui| {
        if let Some(wake) = &state.compose.waker {
            ui.math.set_waker(wake.clone());
        }
        (
            state.timeline_copy.copied(reply),
            ui.source
                .filter(|(id, _)| *id == reply)
                .map(|(_, index)| index),
        )
    })
}

pub(super) fn frames(
    md: Markdown,
    reply: u64,
    (copied, source): (Option<u64>, Option<usize>),
    lang: Lang,
    t: Theme,
) -> Markdown {
    let ordinal = std::cell::Cell::new(0usize);
    md.quote_frame(move |card, frame| {
        let n = ordinal.get();
        ordinal.set(n + 1);
        let id = body_digest(&format!("{reply}-{n}"));
        let done = copied == Some(id);
        let label = if done {
            tr(lang, "コピーしました")
        } else {
            tr(lang, "引用をコピー")
        };
        let value = frame.text.to_owned();
        let button = el()
            .key(format!("quote-copy-{id}"))
            .role("button")
            .label(label)
            .help(label)
            .focusable(true)
            .size(24.0, 24.0)
            .center()
            .radius(6.0)
            .fill(t.surface1)
            .hover_fill(t.interaction_highlight)
            .pin(None, Some(6.0), Some(6.0), None)
            .group_opacity(if done { 1.0 } else { 0.0 }, 1.0)
            .on_press_tx(move |_: &mut State, tx: &mut Tx| {
                copy_with_feedback(tx, reply, id, value.clone());
            })
            .child(
                icon(
                    if done { &icons::CHECK } else { &icons::COPY },
                    metrics::ICON_SM,
                )
                .color(t.foreground_muted),
            );
        col()
            .key(format!("quote-{id}"))
            .w_full()
            .fill(t.surface1)
            .hover_group()
            .child(card.py(12.0).pr(12.0).pl(3.0))
            .child(
                el().pin(Some(0.0), Some(0.0), None, Some(0.0))
                    .w(3.0)
                    .fill(t.surface2),
            )
            .child(button)
    })
    .diagram_frame(move |card, frame| {
        let index = frame.index;
        let showing = source == Some(index);
        let label = if showing {
            tr(lang, "図を表示")
        } else {
            tr(lang, "ソースを表示")
        };
        let content = if showing {
            text(frame.source.to_owned())
                .font(type_scale::code())
                .color(t.foreground)
                .selectable(true)
                .wrap()
        } else {
            card
        };
        col()
            .key(format!("diagram-{reply}-{index}"))
            .w_full()
            .fill(t.surface2)
            .radius(8.0)
            .padding(12.0)
            .child(
                row().w_full().justify_end().child(
                    el().key(format!("diagram-toggle-{reply}-{index}"))
                        .role("button")
                        .label(label)
                        .focusable(true)
                        .px(6.0)
                        .py(3.0)
                        .radius(4.0)
                        .hover_fill(t.interaction_highlight)
                        .on_press_tx(move |_: &mut State, _: &mut Tx| {
                            CONTROLS.with_borrow_mut(|ui| {
                                ui.source = (!showing).then_some((reply, index))
                            });
                        })
                        .child(text(label).font(type_scale::meta()).color(t.accent_bright)),
                ),
            )
            .child(
                col()
                    .w_full()
                    .min_h(56.0)
                    .max_h(480.0)
                    .scroll(ScrollSpec::default())
                    .child(content)
                    .with_scroll_bar(&t),
            )
    })
    .diagram_frame_key((reply, source, t.dark, theme::appearance_revision()))
}

#[test]
fn feedback_expires_at_deadline() {
    let now = 10.0;
    let mut ui = CopyFeedback::default();
    ui.record(1, 42, now);
    ui.record(2, 2, now);
    ui.record(2, 2, now + 0.5);
    assert!(!ui.expire(now + 1.499));
    assert_eq!(ui.copied(1), Some(42));
    assert!(ui.expire(now + 1.5));
    assert_eq!(ui.copied(1), None);
    assert_eq!(ui.copied(2), Some(2));
    assert!(ui.expire(now + 2.0));
    assert_eq!(ui.copied(2), None);
}

#[test]
fn diagram_support_distinguishes_source_fallback() {
    let mut rt = rune::Runtime::new(
        State::default(),
        |state, _| {
            let t = theme::theme(false);
            let md = Markdown::new(
                "```mermaid\nflowchart LR\n A --> B\n```\n\n```mermaid\nunknownDiagram\n```",
            );
            frames(md, 7, version(state, 7), state.settings.lang(), *t)
                .render(&theme::markdown_style(t, &theme::kit(false)))
        },
        (680.0, 800.0),
        rune::Env::new(false, 1.0),
    );
    rt.frame(0.0);
    assert!(rt.find("source").is_some());
    assert!(rt.find("diagram-toggle-7-1").is_none());
    for expected in ["ソースを表示", "図を表示"] {
        assert!(
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some(expected))
        );

        rt.click("diagram-toggle-7-0");
        rt.frame(0.1);
    }
}

#[cfg(test)]
#[path = "../../../tests/support/png_decode.rs"]
mod png_decode;

#[test]
fn markdown_reply_snapshot() {
    use std::fs;
    let mut spec = crate::spec();
    // A taller viewport keeps all six headings and the nested list in the snapshot.
    spec.size = (1280.0, 1140.0);
    spec.scenes = &[("markdown-reply", crate::scenes::markdown_reply_scene)];
    // Rune typesets asynchronously. Warm the actual scene's equation before
    // the one-shot capture so the golden never depends on worker timing.
    let mut state = State::default();
    crate::scenes::markdown_reply_scene(&mut state);
    let mut preview = rune::Runtime::new(state, spec.view, spec.size, rune::Env::new(true, 1.0));
    preview.poll = spec.poll;
    use std::time::{Duration, Instant};
    let deadline = Instant::now() + Duration::from_secs(10);
    loop {
        preview.frame(0.016);
        if preview.find("math").is_some() {
            break;
        }
        assert!(Instant::now() < deadline, "display math did not render");
        std::thread::sleep(Duration::from_millis(10));
    }
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("markdown-reply.png");
    let run = crate::app(spec)
        .args(
            [
                "--scene",
                "markdown-reply",
                "--snap",
                out.to_str().unwrap(),
                "--scale",
                "1",
                "--theme",
                "dark",
                "--chrome",
            ]
            .map(str::to_owned),
        )
        .try_run();
    if let Err(error) = run {
        if error.starts_with("no GPU adapter:")
            && std::env::var_os("PASEO_REQUIRE_GPU_TESTS").is_none_or(|v| v != "1")
        {
            eprintln!("skipping markdown-reply: {error}");
            return;
        }
        panic!("markdown-reply: {error}");
    }
    let golden = crate::test_paths::manifest_dir().join("tests/golden/markdown-reply.png");
    let bytes = fs::read(out).unwrap();
    let (w, h, actual) = png_decode::decode(&bytes).unwrap();
    assert_eq!((w, h), (1280, 1140));
    if std::env::var_os("PASEO_UPDATE_GOLDEN").is_some_and(|v| v == "1") {
        fs::write(&golden, bytes).unwrap();
    }
    let (_, _, expected) = png_decode::decode(&fs::read(golden).unwrap()).unwrap();
    let changed = actual
        .as_chunks::<4>()
        .0
        .iter()
        .zip(expected.as_chunks::<4>().0)
        .filter(|(a, b)| a.iter().zip(*b).any(|(x, y)| x.abs_diff(*y) > 16))
        .count();
    assert!(changed < 1024, "{changed} changed pixels");
}
