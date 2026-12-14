use super::{card, page, section, setting_row, switch};
use crate::preferences::UsageDisplay;
use crate::state::{State, update_settings};
use crate::theme::{Theme, type_scale};
use rune::{Color, El, el, row, text};

fn display_as(current: UsageDisplay, t: &Theme) -> El {
    let mut group = row()
        .key("usage-display-as")
        .role("radiogroup")
        .label("割合")
        .padding(2.0)
        .gap(2.0)
        .radius(8.0)
        .fill(t.surface2);
    for (key, label, mode) in [
        ("usage-display-used", "使用済み", UsageDisplay::Used),
        ("usage-display-remaining", "残り", UsageDisplay::Remaining),
    ] {
        let selected = mode == current;
        group.push_child(
            el().key(key)
                .role("radio")
                .label(label)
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
                    text(label)
                        .font(type_scale::sm_medium())
                        .color(if selected {
                            t.foreground
                        } else {
                            t.foreground_muted
                        }),
                )
                .on_press(move |state: &mut State| {
                    update_settings(state, |s| s.usage.display_as = mode)
                }),
        );
    }
    group
}

pub(super) fn usage_page(state: &State, t: &Theme) -> El {
    let settings = &state.settings;
    let label = "サイドバーに概要を表示";
    let sidebar = switch(
        "usage-show-in-sidebar",
        label,
        settings.usage_in_sidebar(),
        false,
        t,
        |state| update_settings(state, |s| s.set_usage_in_sidebar(!s.usage_in_sidebar())),
    );
    let options = card(
        "settings-usage-options",
        vec![
            setting_row(
                "割合",
                None,
                Some(display_as(settings.usage.display_as, t)),
                t,
            ),
            setting_row(
                label,
                Some("ピン留めした期間をサイドバーの下部に表示します".into()),
                Some(sidebar),
                t,
            ),
        ],
        t,
    );
    let mut sources = section("settings-usage-sources", "ソース", t);
    if state.usage_reports.is_empty() {
        sources.push_child(
            text("使用状況データがありません")
                .key("usage-sources-empty")
                .font(type_scale::base())
                .color(t.foreground_muted),
        );
    } else {
        let rows = state
            .usage_reports
            .iter()
            .map(|report| {
                let id = report.id.clone();
                let visible = report.is_visible(&settings.usage);
                let title = &report.source_label;
                let label = match &report.account_label {
                    Some(account) => format!("{title} · {account}"),
                    None => title.clone(),
                };
                let toggle = switch(
                    format!("usage-source-toggle-{id}"),
                    label,
                    visible,
                    false,
                    t,
                    move |state| {
                        update_settings(state, |s| {
                            s.usage.card_visibility.insert(id.clone(), !visible);
                        })
                    },
                );
                setting_row(title, report.account_label.clone(), Some(toggle), t)
            })
            .collect();
        sources.push_child(card("settings-usage-sources-card", rows, t));
    }
    page("settings-usage", "使用状況", None, t)
        .child(options.mb(24.0))
        .child(sources)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn settings_usage_controls_update_display_and_sidebar() {
        let mut rt = Runtime::new(
            State::default(),
            crate::view,
            (1280., 800.),
            Env::new(true, 1.),
        );
        rt.frame(0.);
        rt.click("sidebar-settings");
        rt.click("settings-nav-usage");
        assert!(rt.find("settings-usage").is_some());
        rt.click("usage-display-remaining");
        assert_eq!(rt.state.settings.usage.display_as, UsageDisplay::Remaining);
        rt.click("usage-display-used");
        assert_eq!(rt.state.settings.usage.display_as, UsageDisplay::Used);
        rt.click("usage-show-in-sidebar");
        assert!(!rt.state.settings.usage_in_sidebar());
    }

    #[test]
    fn settings_usage_visibility_filters_meters_and_popover_by_report() {
        let mut state = State::default();
        let mut second = state.usage_reports[0].clone();
        second.id = "claude:other".into();
        second.account_label = Some("Other".into());
        state.usage_reports[1] = second;
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        rt.frame(0.);
        assert!(rt.find("usage-value-claude:mock/five_hour").is_some());
        rt.click("sidebar-settings");
        rt.click("settings-nav-usage");
        rt.click("usage-source-toggle-claude:mock");
        assert_eq!(
            rt.state.settings.usage.card_visibility.get("claude:mock"),
            Some(&false)
        );
        assert!(rt.find("usage-source-toggle-claude:mock").is_some());
        rt.click("settings-back");
        assert!(rt.find("usage-value-claude:mock/five_hour").is_none());
        assert!(rt.find("usage-value-claude:other/five_hour").is_some());
        rt.click("sidebar-usage");
        assert!(rt.find("usage-report-claude:mock").is_none());
        assert!(rt.find("usage-report-claude:other").is_some());
    }
}
