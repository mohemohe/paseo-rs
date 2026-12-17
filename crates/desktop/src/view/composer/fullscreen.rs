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

/// The fullscreen composer of an unfocused pane, mirroring `editor()`: the same pinned panel,
/// toggle and send silhouette, but with the pane's own draft text (no live `TextArea`) and keys
/// scoped to the pane. Pressing the body focuses the pane (restoring its fullscreen state);
/// pressing the toggle leaves its fullscreen state without focusing the pane.
pub(super) fn inactive_editor(
    state: &State,
    owner: &ComposerDraftKey,
    id: Option<u64>,
    t: &Theme,
    chrome: super::super::Chrome,
) -> El {
    let lang = state.settings.lang();
    let keys = Keys::pane(id);
    let pane_width = chrome.pane_toolbar_width(id);
    let width = Some(pane_width.unwrap_or(0.0) - 2.0 * TOOLBAR_OVERHANG);
    let draft = state.composer_text(owner);
    let empty = draft.is_empty();
    let placeholder = placeholder_with_hint(lang, width, false, "").0;
    let display = if empty {
        placeholder.to_owned()
    } else {
        draft.to_owned()
    };
    let body = col()
        .key(keys.get("composer-text"))
        .w_full()
        .min_h(46.0)
        .grow(1.0)
        .cursor(rune::Cursor::Text)
        // Act on the press itself, before the pane swap replaces this surface, so the focus
        // request lands on the real editor in the same interaction.
        .press_on_down()
        .on_press_tx(move |state: &mut State, tx: &mut Tx| {
            if let Some(id) = id {
                state.focus_pane(id);
            }
            tx.focus(COMPOSER_INPUT_KEY, false);
        })
        .child(
            text(display)
                .key(keys.get("composer-draft"))
                .font(type_scale::content())
                .color(if empty {
                    t.foreground_extra_muted
                } else {
                    t.foreground
                })
                .w_full()
                .wrap(),
        );
    col()
        .key(keys.get("composer-box"))
        .role("form")
        .label(tr(lang, "全画面表示"))
        .pin(Some(0.0), Some(0.0), Some(0.0), Some(0.0))
        .fill(t.surface1)
        .padding(16.0)
        .gap(12.0)
        .child(inactive_toggle(lang, t, owner, keys.clone()))
        .child(body)
        .child(
            send_silhouette(t)
                .key(keys.get("composer-send-silhouette"))
                .self_end(),
        )
}

fn inactive_toggle(lang: Lang, t: &Theme, owner: &ComposerDraftKey, keys: Keys) -> El {
    let label = tr(lang, "全画面表示を終了");
    let owner_press = owner.clone();
    let mut button = el()
        .key(keys.get("composer-collapse"))
        .role("button")
        .label(label)
        .help(label)
        .focusable(true)
        .preserve_focus_on_press(true)
        .size(DISC, DISC)
        .radius(DISC / 2.0)
        .center()
        .hover_fill(t.surface2)
        .child(icon(&MINIMIZE, metrics::ICON_MD).color(t.foreground_muted))
        .on_press_tx(move |state: &mut State, _tx| {
            state.compose.fullscreen_owners.remove(&owner_press);
        })
        .self_end();
    if let Some(pane) = keys.pane_id() {
        // Tell the pane's leaf observer that this press belongs to a control, so it does not
        // focus the pane: exiting fullscreen must not swap the active composer.
        button = button.on_any_press(move |state: &mut State, button, p, _| {
            if button == rune::PointerButton::Primary
                && (0.0..p.w).contains(&p.x)
                && (0.0..p.h).contains(&p.y)
            {
                state.compose.pane_toolbar_press = Some(pane);
            }
        });
    }
    button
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
