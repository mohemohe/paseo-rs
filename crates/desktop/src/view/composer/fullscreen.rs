use super::*;

static MAXIMIZE: Icon = Icon {
    name: "composer-maximize-2",
    view: 24.0,
    body: r#"<path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" d="M15 3h6v6m0-6-7 7M9 21H3v-6m0 6 7-7"/>"#,
};

static MINIMIZE: Icon = Icon {
    name: "composer-minimize-2",
    view: 24.0,
    body: r#"<path fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" d="M4 14h6v6m0-6-7 7M20 10h-6V4m0 6 7-7"/>"#,
};

pub(super) fn toggle(lang: Lang, t: &Theme, fullscreen: bool) -> El {
    let (key, label, glyph) = if fullscreen {
        ("composer-collapse", tr(lang, "全画面表示を終了"), &MINIMIZE)
    } else {
        ("composer-expand", tr(lang, "全画面表示"), &MAXIMIZE)
    };
    let button = el()
        .key(key)
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .preserve_focus_on_press(true)
        .size(DISC, DISC)
        .radius(DISC / 2.0)
        .center()
        .hover_fill(t.surface2)
        .child(icon(glyph, metrics::ICON_MD).color(t.foreground_muted))
        .on_press_tx(move |state: &mut State, tx| {
            state.compose.fullscreen = !fullscreen;
            tx.focus(COMPOSER_INPUT_KEY, false);
        });
    if fullscreen {
        button.self_end()
    } else {
        button.pin(Some(0.0), Some(-TOOLBAR_OVERHANG), None, None)
    }
}

// Keep the same keyed TextArea and its edit callbacks. Only the presentation changes.
pub(super) fn editor(state: &State, t: &Theme, chrome: super::super::Chrome) -> El {
    let lang = state.settings.lang();
    let Some(owner) = state.selected_composer_key() else {
        return el();
    };
    let keys = Keys::active();
    let mut panel = col()
        .key("composer-box")
        .role("form")
        .label(tr(lang, "全画面表示"))
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(t.surface1)
        .padding(16.0)
        .gap(12.0)
        .child(toggle(lang, t, true))
        .child(
            text_surface(state, t, false, chrome, keys.clone(), &owner)
                .h(0.0)
                .grow(1.0),
        );
    if let Some(notice) = composer::selected_notice(state) {
        panel.push_child(
            text(notice)
                .role("status")
                .font(type_scale::sm())
                .color(t.foreground_muted),
        );
    }
    panel.child(primary_disc(state, t, keys).self_end())
}
