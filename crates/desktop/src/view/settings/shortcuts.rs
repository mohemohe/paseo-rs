use super::*;
use crate::preferences::SendShortcut;
use crate::shortcuts::{self as bindings, Binding};
use crate::view::action_button;

pub(super) fn shortcuts_page(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let mut content = page("settings-shortcuts", tr(lang, "ショートカット"), None, t);
    if state
        .prefs
        .shortcut_overrides()
        .is_some_and(|map| !map.is_empty())
    {
        let reset = tr(lang, "すべてリセット");
        content.push_child(row().mb(12.).child(action_button(
            "shortcut-reset-all",
            reset,
            reset,
            true,
            t.surface3,
            t.foreground,
            |s, _| {
                s.shortcut_capture = None;
                s.prefs.reset_shortcut(None);
            },
        )));
    }
    for (title, slug) in bindings::SECTIONS.into_iter().zip([
        "general",
        "workspaces",
        "panes",
        "layout",
        "agent-input",
    ]) {
        let key = format!("settings-shortcuts-{slug}");
        let mut rows: Vec<_> = bindings::rows()
            .filter(|b| b.section == title)
            .map(|b| shortcut_row(state, b, t))
            .collect();
        if slug == "agent-input" {
            let keys = match state.settings.send_shortcut {
                SendShortcut::Enter => "↵".to_owned(),
                SendShortcut::ModEnter => rune::Chord::parse("mod+enter").unwrap().label(),
            };
            rows.push(setting_row(
                tr(lang, "メッセージを送信"),
                None,
                Some(value_text("shortcut-send", keys, t)),
                t,
            ));
        }
        content.push_child(section(key.clone(), tr(lang, title), t).child(card(
            format!("{key}-card"),
            rows,
            t,
        )));
    }
    content
}

fn shortcut_row(state: &State, binding: &Binding, t: &Theme) -> El {
    let lang = state.settings.lang();
    let id = binding.id;
    let label = tr(lang, binding.label);
    let button = |verb, name, handler: fn(&mut State, &'static str)| {
        let title = tr(lang, name);
        action_button(
            format!("shortcut-{verb}-{id}"),
            title,
            format!("{label} {title}"),
            true,
            t.surface3,
            t.foreground,
            move |s, tx| {
                s.shortcut_capture = None;
                handler(s, id);
                if s.shortcut_capture.is_some() {
                    tx.focus(format!("shortcut-cancel-{id}"), false);
                }
            },
        )
    };
    let mut controls = row().gap(6.).center_y();
    let hint = if state.shortcut_capture == Some(id) {
        controls.push_child(button("cancel", "キャンセル", |_, _| {}));
        Some(
            tr(
                lang,
                if binding.indexed() {
                    "最後に1〜9の数字を入力してください。"
                } else {
                    "ショートカットを押してください..."
                },
            )
            .to_owned(),
        )
    } else {
        let keys = binding.keys(&state.prefs);
        controls.push_child(value_text(
            format!("shortcut-keys-{id}"),
            keys.as_deref().unwrap_or(tr(lang, "未設定")).to_owned(),
            t,
        ));
        controls.push_child(button("edit", if lang == Lang::En { "再割り当て" } else { "変更" }, |s, id| {
            s.shortcut_capture = Some(id)
        }));
        if keys.is_some() {
            controls.push_child(button("clear", "クリア", |s, id| {
                s.prefs.set_shortcut(id, None)
            }));
        }
        if state
            .prefs
            .shortcut_overrides()
            .is_some_and(|map| map.contains_key(id))
        {
            controls.push_child(button("reset", "リセット", |s, id| {
                s.prefs.reset_shortcut(Some(id))
            }));
        }
        binding
            .conflict(&state.prefs)
            .map(|other| trf(lang, "{0} でも使われています", &[tr(lang, other)]))
    };
    setting_row(label, hint, Some(controls), t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Key, KeyEvent, Runtime};

    #[test]
    fn english_controls_capture_clear_cancel_and_reset() {
        let mut state = State::default();
        crate::scenes::settings_scene(&mut state);
        state.settings.language = "en".into();
        state.settings_section = SettingsSection::Shortcuts;
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        rt.on_key = crate::spec().on_key;
        rt.frame(0.);
        let id = bindings::COMMAND_CENTER;
        let edit = format!("shortcut-edit-{id}");
        let clear = format!("shortcut-clear-{id}");
        let reset = format!("shortcut-reset-{id}");
        let key = |key| KeyEvent {
            key,
            mods: Default::default(),
        };
        let shown = |rt: &Runtime<State>, label: &str| {
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some(label))
        };
        assert!(shown(&rt, "Toggle command center"));
        assert!(shown(&rt, "Clear"));
        assert!(shown(&rt, "Rebind"));
        rt.click(&edit);
        assert_eq!(rt.state.shortcut_capture, Some(id));
        assert!(shown(&rt, "Press shortcut..."));
        rt.key(key(Key::Backspace));
        rt.frame(0.);
        assert_eq!(rt.state.shortcut_capture, Some(id));
        rt.key(key(Key::Escape));
        rt.frame(0.);
        assert_eq!(rt.state.shortcut_capture, None);
        assert!(rt.state.prefs.shortcut_overrides().is_none());
        rt.frame(0.);
        rt.click(&edit);
        rt.key(key(Key::Delete));
        rt.frame(0.);
        assert_eq!(rt.state.prefs.shortcut_overrides().unwrap()[id], "Delete");
        assert!(shown(&rt, "Reset all"));
        rt.click(&clear);
        assert!(shown(&rt, "Not set"));
        rt.click(&reset);
        assert!(
            !rt.state
                .prefs
                .shortcut_overrides()
                .unwrap()
                .contains_key(id)
        );
        rt.click(&clear);
        rt.click("shortcut-reset-all");
        assert!(rt.state.prefs.shortcut_overrides().is_none());
    }
}
