//! A host's Appearance section (upstream `HostAppearanceSection`).

use super::{card, section, setting_row};
use crate::host_appearance::{
    BADGES, COLORS, Choice, HostLook, ICONS, choice_label, host_look, set_host_appearance, swatch,
};
use crate::i18n::{Lang, tr};
use crate::icons;
use crate::state::{HostAppearanceMenu, State, host_label_for};
use crate::theme::{Theme, type_scale};
use rune::{El, col, icon, row, text};
use rune_kit::{Kit, Menu, MenuItem, Placement};

/// A dropdown over one stored field. `leading` draws a choice's glyph; `auto` offers the default.
#[allow(clippy::too_many_arguments)]
fn picker(
    state: &State,
    server_id: &str,
    menu: HostAppearanceMenu,
    title: &'static str,
    current: String,
    selected: Option<&str>,
    auto: Option<String>,
    leading: impl Fn(Option<&'static str>) -> Option<El>,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    let (slug, field, choices): (_, _, &'static [Choice]) = match menu {
        HostAppearanceMenu::Icon => ("icon", "icon", &ICONS),
        HostAppearanceMenu::Color => ("color", "color", &COLORS),
        HostAppearanceMenu::Badge => ("badge", "badgeDisplay", &BADGES),
    };
    let open = state.host_management.appearance_menu == Some(menu);
    let trigger = row()
        .key(format!("host-appearance-{slug}"))
        .role("button")
        .focusable(true)
        .expanded(open)
        .label(format!("{title}: {current}"))
        .center_y()
        .gap(8.)
        .px(12.)
        .py(6.)
        .radius(6.)
        .fill(t.surface2)
        .hover_fill(t.surface_hover)
        .children(leading(selected.and_then(|key| {
            choices.iter().map(|c| c.0).find(|choice| *choice == key)
        })))
        .child(text(current).font(type_scale::base()).color(t.foreground))
        .child(icon(&icons::CHEVRON_DOWN, 16.).color(t.foreground_muted))
        .on_press(move |s: &mut State| {
            s.host_management.appearance_menu = (!open).then_some(menu);
        });
    let item = |label: String, value: Option<&'static str>| {
        let id = server_id.to_owned();
        let item = MenuItem::new(label)
            .key(format!(
                "host-appearance-{slug}-{}",
                value.unwrap_or("auto")
            ))
            .checked(selected == value)
            .on_select(move |s: &mut State| {
                s.host_management.appearance_menu = None;
                set_host_appearance(s, &id, field, value);
            });
        match leading(value) {
            Some(lead) => item.lead(lead),
            None => item,
        }
    };
    let mut list = Menu::new(format!("host-appearance-{slug}-menu"))
        .label(title)
        .trigger(trigger)
        .open(open)
        .placement(Placement::BottomEnd)
        .min_width(200.);
    if let Some(auto) = auto {
        list = list.item(item(auto, None)).separator();
    }
    for choice in choices {
        list = list.item(item(choice_label(lang, choice).to_owned(), Some(choice.0)));
    }
    list.on_close(|s: &mut State| s.host_management.appearance_menu = None)
        .build(kit, layer)
}

pub(super) fn host_appearance_section(
    state: &State,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> Option<El> {
    let lang = state.settings.lang();
    let server_id = state.settings_target_server_id()?;
    let look = host_look(state, server_id);
    let auto = match (lang, look.detected) {
        (Lang::Ja, Some(kind)) => format!("自動 ({})", kind.1),
        (Lang::En, Some(kind)) => format!("Auto ({})", kind.2),
        (Lang::Ja, None) => "自動".to_owned(),
        (Lang::En, None) => "Auto".to_owned(),
    };
    let tinted = |key: &'static str| {
        HostLook {
            color: look.color,
            chosen: ICONS.iter().find(|choice| choice.0 == key),
            detected: None,
            badge: None,
        }
        .glyph(14., t)
    };
    let icon_title = tr(lang, "アイコン");
    let icon_menu = picker(
        state,
        server_id,
        HostAppearanceMenu::Icon,
        icon_title,
        look.chosen
            .map_or_else(|| auto.clone(), |c| choice_label(lang, c).to_owned()),
        look.chosen.map(|choice| choice.0),
        Some(auto.clone()),
        |key| {
            Some(tinted(
                key.or(look.detected.map(|c| c.0)).unwrap_or("server"),
            ))
        },
        t,
        kit,
        layer,
    );
    let (color_title, badge_title) = match lang {
        Lang::Ja => ("色", "サイドバーのバッジ"),
        Lang::En => ("Color", "Sidebar badge"),
    };
    let color = COLORS.iter().find(|choice| choice.0 == look.color)?;
    let color_menu = picker(
        state,
        server_id,
        HostAppearanceMenu::Color,
        color_title,
        choice_label(lang, color).to_owned(),
        Some(color.0),
        None,
        |key| key.map(|key| swatch(key, t)),
        t,
        kit,
        layer,
    );
    let mut rows = vec![
        setting_row(icon_title, None, Some(icon_menu), t),
        setting_row(color_title, None, Some(color_menu), t),
    ];
    if let Some(badge) = look.badge {
        let badge_menu = picker(
            state,
            server_id,
            HostAppearanceMenu::Badge,
            badge_title,
            choice_label(lang, badge).to_owned(),
            Some(badge.0),
            None,
            |_| None,
            t,
            kit,
            layer,
        );
        rows.push(setting_row(badge_title, None, Some(badge_menu), t));
        // The badge the sidebar itself draws, so the preview cannot drift from it.
        rows.push(
            col()
                .key("host-appearance-preview")
                .w_full()
                .px(16.)
                .py(12.)
                .gap(2.)
                .fill(t.surface_sidebar)
                .child(
                    text("my-workspace")
                        .font(type_scale::base())
                        .color(t.foreground),
                )
                .children(look.badge(
                    "host-appearance-preview-badge".to_owned(),
                    &host_label_for(state, server_id),
                    t,
                )),
        );
    }
    Some(
        section("settings-host-appearance", tr(lang, "外観"), t).child(card(
            "settings-host-appearance-card",
            rows,
            t,
        )),
    )
}
