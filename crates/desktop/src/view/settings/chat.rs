use super::*;
use crate::preferences::{SendBehavior, SendShortcut};
use crate::state::update_settings;

fn segments<T: Copy + Eq + 'static, const N: usize>(
    key: &'static str,
    label: &'static str,
    current: T,
    options: [(T, &'static str, &'static str); N],
    select: fn(&mut State, T),
    t: &Theme,
) -> El {
    row()
        .key(key)
        .role("radiogroup")
        .label(label)
        .padding(2.0)
        .gap(2.0)
        .radius(8.0)
        .fill(t.surface2)
        .children(options.into_iter().map(|(preference, slug, title)| {
            let selected = preference == current;
            el().key(format!("{key}-{slug}"))
                .role("radio")
                .label(format!("{label}: {title}"))
                .checked(selected)
                .focusable(true)
                .min_h(28.0)
                .px(12.0)
                .center()
                .radius(6.0)
                .fill(if selected {
                    t.surface3
                } else {
                    Color::TRANSPARENT
                })
                .hover_fill(if selected {
                    t.surface3
                } else {
                    t.surface_hover
                })
                .child(
                    text(title)
                        .font(type_scale::sm_medium())
                        .color(if selected {
                            t.foreground
                        } else {
                            t.foreground_muted
                        }),
                )
                .on_press(move |state: &mut State| select(state, preference))
        }))
}

pub(super) fn chat_page(state: &State, t: &Theme) -> El {
    let s = &state.settings;
    let shortcut = segments(
        "settings-send-shortcut",
        "送信ショートカット",
        s.send_shortcut,
        [
            (SendShortcut::Enter, "enter", "Enter"),
            (SendShortcut::ModEnter, "mod-enter", "⌘+Enter"),
        ],
        |state, value| update_settings(state, |s| s.send_shortcut = value),
        t,
    );
    let behavior = segments(
        "settings-send-behavior",
        "デフォルトの送信",
        s.send_behavior,
        [
            (SendBehavior::Interrupt, "interrupt", "中断"),
            (SendBehavior::Steer, "steer", "指示"),
            (SendBehavior::Queue, "queue", "キュー"),
        ],
        |state, value| update_settings(state, |s| s.send_behavior = value),
        t,
    );
    let (key, suffix) = match s.send_shortcut {
        SendShortcut::Enter if !state.supports_agent_message_queue() => ("Enter", ""),
        SendShortcut::Enter if s.send_behavior == SendBehavior::Queue => {
            ("Enter", "Command/Ctrl+Enterで送信。")
        }
        SendShortcut::Enter => ("Enter", "Command/Ctrl+Enterでキューに追加。"),
        SendShortcut::ModEnter => ("⌘+Enter", "Enterで改行します。"),
    };
    let hint = match s.send_behavior {
        SendBehavior::Interrupt => format!("エージェント実行中、{key}で中断します。{suffix}"),
        SendBehavior::Steer => {
            format!("エージェント実行中、{key}で現在のターンに指示を送ります。{suffix}")
        }
        SendBehavior::Queue if !state.supports_agent_message_queue() => {
            "キュー非対応のホストでは現在のターンに指示を送ります。".into()
        }
        SendBehavior::Queue => format!("エージェント実行中、{key}でキューに追加します。{suffix}"),
    };
    let label = "常に思考プロセスを展開";
    let reasoning = switch(
        "settings-auto-expand-reasoning",
        label,
        s.auto_expand_reasoning,
        false,
        t,
        |state| {
            update_settings(state, |s| {
                s.auto_expand_reasoning = !s.auto_expand_reasoning
            })
        },
    );
    page("settings-chat", "チャットとペイン", None, t)
        .child(section("settings-sending", "送信", t).child(card(
            "settings-sending-card",
            vec![
                setting_row("送信ショートカット", None, Some(shortcut), t),
                setting_row("デフォルトの送信", Some(hint), Some(behavior), t),
            ],
            t,
        )))
        .child(
            section("settings-detail-level", "詳細レベル", t).child(card(
                "settings-detail-level-card",
                vec![setting_row(
                    label,
                    Some(
                        "デフォルトでAIのエージェント思考・推論ブロックを完全に展開して表示します"
                            .into(),
                    ),
                    Some(reasoning),
                    t,
                )],
                t,
            )),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};
    #[test]
    fn settings_device_navigation_and_chat() {
        let mut state = State::default();
        state.settings.send_behavior = SendBehavior::Queue;
        state.settings.send_shortcut = SendShortcut::Enter;
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        rt.frame(0.);
        rt.click("sidebar-settings");
        for slug in ["shortcuts", "notifications", "about", "chat"] {
            rt.click(&format!("settings-nav-{slug}"));
            assert!(rt.find(&format!("settings-{slug}")).is_some());
        }
        let before = rt.state.settings.auto_expand_reasoning;
        rt.click("settings-auto-expand-reasoning");
        assert_ne!(before, rt.state.settings.auto_expand_reasoning);
        rt.click("settings-send-shortcut-mod-enter");
        assert_eq!(rt.state.settings.send_shortcut, SendShortcut::ModEnter);
        assert_eq!(rt.state.settings.send_behavior, SendBehavior::Queue);
        rt.click("settings-send-behavior-steer");
        assert_eq!(rt.state.settings.send_behavior, SendBehavior::Steer);
        rt.click("settings-send-behavior-queue");
        assert_eq!(rt.state.settings.send_behavior, SendBehavior::Queue);
    }
}
