use super::*;
use crate::preferences::SendShortcut;
use crate::shortcuts::{self as bindings, Binding};
use crate::view::{action_button, sidebar::shortcut_chord};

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
                s.shortcut_pending = None;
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
                s.shortcut_pending = None;
                s.shortcut_capture = None;
                handler(s, id);
                if s.shortcut_capture.is_some() {
                    tx.focus(format!("shortcut-cancel-{id}"), false);
                }
            },
        )
    };
    let mut controls = row().gap(6.).center_y();
    let hint = if let Some(capture) = state.shortcut_capture.as_ref().filter(|c| c.id == id) {
        let labels = capture.labels();
        let empty = labels.is_empty();
        let combo = capture.combo();
        let complete = combo.is_some();
        if !empty {
            controls.push_child(shortcut_chord(labels, t).key(format!("shortcut-keys-{id}")));
            let done = tr(lang, "完了 (ショートカット)").trim_end_matches(" (ショートカット)");
            controls.push_child(action_button(
                format!("shortcut-done-{id}"),
                done,
                format!("{label} {done}"),
                complete,
                t.surface3,
                t.foreground,
                move |s, _| {
                    if let Some(combo) = &combo {
                        s.prefs.set_shortcut(id, Some(combo.clone()));
                        s.shortcut_pending = None;
                        s.shortcut_capture = None;
                    }
                },
            ));
        }
        controls.push_child(button("cancel", "キャンセル", |_, _| {}));
        if !complete && binding.indexed() {
            Some(tr(lang, "最後に1〜9の数字を入力してください。").to_owned())
        } else if empty {
            Some(tr(lang, "ショートカットを押してください...").to_owned())
        } else {
            None
        }
    } else {
        let keys = binding.labels(&state.prefs);
        let key = format!("shortcut-keys-{id}");
        controls.push_child(match keys.as_deref() {
            None => value_text(key, tr(lang, "未設定"), t),
            Some([single]) => value_text(key, single.clone(), t),
            Some(labels) => shortcut_chord(labels.to_vec(), t).key(key),
        });
        controls.push_child(button(
            "edit",
            if lang == Lang::En {
                "再割り当て"
            } else {
                "変更"
            },
            |s, id| s.shortcut_capture = Some(bindings::Capture::new(id)),
        ));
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
    fn japanese_capture_edits_and_round_trips_a_sequence() {
        let mut state = State::default();
        crate::scenes::settings_scene(&mut state);
        state.settings_section = SettingsSection::Shortcuts;
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        rt.on_key = crate::spec().on_key;
        rt.frame(0.);
        let id = bindings::COMMAND_CENTER;
        let edit = format!("shortcut-edit-{id}");
        let done = format!("shortcut-done-{id}");
        let shown = |rt: &Runtime<State>, label: &str| {
            rt.elements()
                .iter()
                .any(|e| e.text.as_deref() == Some(label))
        };
        let mut first = KeyEvent::from(Key::Command('k'));
        first.mods.cmd = true;
        let first_name = if cfg!(target_os = "macos") {
            "Cmd+K"
        } else {
            "Ctrl+K"
        };
        let first_label = rune::Chord::parse(first_name).unwrap().label();
        assert!(rt.find(&done).is_none());
        rt.click(&edit);
        assert!(rt.find(&done).is_none());
        rt.key(first.clone());
        rt.repeat_key(first);
        rt.key(Key::Text("x".into()).into());
        rt.frame(0.);
        assert!(shown(&rt, "完了"));
        assert!(shown(&rt, "X"));
        rt.key(Key::Backspace.into());
        rt.key(Key::Text("j".into()).into());
        rt.frame(0.);
        assert!(shown(&rt, &first_label));
        assert!(shown(&rt, "J"));
        assert!(!shown(&rt, "X"));
        assert!(rt.state.prefs.shortcut_overrides().is_none());
        rt.click(&done);
        assert_eq!(
            rt.state.prefs.shortcut_overrides().unwrap()[id],
            format!("{first_name} J")
        );
        assert_eq!(bindings::caps(id, &rt.state), [first_label, "J".into()]);
        assert!(rt.find(&done).is_none());
        assert!(shown(&rt, "J"));
        rt.click(&edit);
        rt.key(Key::Delete.into());
        rt.key(Key::Escape.into());
        rt.frame(0.);
        assert!(rt.state.shortcut_capture.is_none());
        assert_eq!(
            rt.state.prefs.shortcut_overrides().unwrap()[id],
            format!("{first_name} J")
        );
    }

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
        assert_eq!(rt.state.shortcut_capture.as_ref().map(|c| c.id), Some(id));
        assert!(shown(&rt, "Press shortcut..."));
        rt.key(key(Key::Backspace));
        rt.frame(0.);
        assert_eq!(rt.state.shortcut_capture.as_ref().map(|c| c.id), Some(id));
        rt.key(key(Key::Escape));
        rt.frame(0.);
        assert!(rt.state.shortcut_capture.is_none());
        assert!(rt.state.prefs.shortcut_overrides().is_none());
        rt.frame(0.);
        rt.click(&edit);
        rt.key(key(Key::Delete));
        rt.frame(0.);
        assert!(shown(&rt, "Done"));
        assert!(rt.state.prefs.shortcut_overrides().is_none());
        rt.click(&format!("shortcut-done-{id}"));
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

    #[test]
    fn clearing_or_resetting_discards_a_pending_sequence() {
        let id = bindings::COMMAND_CENTER;
        for button in [
            format!("shortcut-clear-{id}"),
            format!("shortcut-reset-{id}"),
            "shortcut-reset-all".into(),
        ] {
            let mut state = State::default();
            crate::scenes::settings_scene(&mut state);
            state.settings_section = SettingsSection::Shortcuts;
            state.prefs.set_shortcut(id, Some("Mod+K J".into()));
            let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
            rt.on_key = crate::spec().on_key;
            rt.frame(0.);
            let mut first = KeyEvent::from(Key::Command('k'));
            first.mods.cmd = true;
            rt.key(first);
            rt.frame(0.);
            assert!(rt.state.shortcut_pending.is_some());
            rt.click(&button);
            assert!(rt.state.shortcut_pending.is_none(), "{button}");
            rt.key(Key::Text("j".into()).into());
            rt.frame(0.);
            assert!(rt.state.command_center.is_none());
        }
    }
}
