use super::{card, page, section, setting_row, switch, value_text};
use crate::i18n::{Lang, tr, trf};
use crate::preferences::UsageDisplay;
use crate::preferences::UsagePin;
use crate::sidebar_model::{UsageReportView, effective_pins, format_pct, usage_reset_label};
use crate::state::{State, update_settings};
use crate::theme::{Theme, type_scale};
use rune::{Color, El, el, row, text};

fn display_as(lang: Lang, current: UsageDisplay, t: &Theme) -> El {
    let mut group = row()
        .key("usage-display-as")
        .role("radiogroup")
        .label(tr(lang, "割合"))
        .padding(2.0)
        .gap(2.0)
        .radius(8.0)
        .fill(t.surface2);
    for (key, label, mode) in [
        (
            "usage-display-used",
            tr(lang, "使用済み"),
            UsageDisplay::Used,
        ),
        (
            "usage-display-remaining",
            tr(lang, "残り"),
            UsageDisplay::Remaining,
        ),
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
    let lang = settings.lang();
    let remote = state.managed_host.is_some();
    let mut page = page("settings-usage", tr(lang, "使用状況"), None, t);
    if !remote {
        let label = tr(lang, "サイドバーに概要を表示");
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
                    tr(lang, "割合"),
                    None,
                    Some(display_as(lang, settings.usage.display_as, t)),
                    t,
                ),
                setting_row(
                    label,
                    Some(tr(lang, "ピン留めした期間をサイドバーの下部に表示します").into()),
                    Some(sidebar),
                    t,
                ),
            ],
            t,
        );
        page.push_child(options.mb(24.0));
    }
    let mut sources = section("settings-usage-sources", tr(lang, "ソース"), t);
    let reports = if remote {
        match &state.remote_settings.data.usage {
            None => {
                return page.child(value_text(
                    "usage-sources-loading",
                    tr(lang, "読み込み中…"),
                    t,
                ));
            }
            Some(Err(error)) => {
                return page.child(
                    text(trf(lang, "使用状況を更新できません: {0}", &[error]))
                        .key("usage-sources-error")
                        .font(type_scale::sm())
                        .color(t.status_danger)
                        .w_full()
                        .wrap(),
                );
            }
            Some(Ok(reports)) => reports,
        }
    } else {
        &state.usage_reports
    };
    if reports.is_empty() {
        return page.child(
            sources.child(
                text(tr(lang, "使用状況データがありません"))
                    .key("usage-sources-empty")
                    .font(type_scale::base())
                    .color(t.foreground_muted),
            ),
        );
    }
    let mut ordered: Vec<_> = reports.iter().collect();
    if remote {
        ordered.sort_by_key(|report| {
            settings
                .usage
                .card_order
                .iter()
                .position(|id| id == &report.id)
                .unwrap_or(usize::MAX)
        });
        let pins = effective_pins(reports, &settings.usage);
        for report in ordered {
            sources
                .push_child(report_card(report, settings.usage.display_as, &pins, lang, t).mt(12.));
        }
        return page.child(sources);
    }
    let rows = ordered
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
    page.child(sources)
}

fn report_card(
    report: &UsageReportView,
    display: UsageDisplay,
    pins: &[UsagePin],
    lang: Lang,
    t: &Theme,
) -> El {
    let title = match &report.account_label {
        Some(account) => format!("{} · {account}", report.source_label),
        None => report.source_label.clone(),
    };
    let mut rows = vec![setting_row(&title, report.plan_label.clone(), None, t)];
    if let Some(problem) = &report.problem {
        rows.push(
            text(problem.clone())
                .w_full()
                .wrap()
                .padding(16.)
                .font(type_scale::sm())
                .color(t.status_danger),
        );
    }
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| {
            i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX)
        });
    let metric = |label: String, value: String, reset: Option<&str>, pin: UsagePin| {
        let mut control = row().gap(6.).center_y();
        if pins.contains(&pin) {
            control.push_child(
                rune::icon(&crate::icons::PIN, crate::theme::metrics::ICON_XS)
                    .label(tr(lang, "ピン留め済み"))
                    .color(t.accent),
            );
        }
        control.push_child(text(value).font(type_scale::base()).color(t.foreground));
        setting_row(
            &label,
            reset.and_then(|r| usage_reset_label(r, now_ms, lang)),
            Some(control),
            t,
        )
    };
    for window in &report.windows {
        let value = window
            .display_percent(display)
            .map(|pct| match display {
                UsageDisplay::Used => trf(lang, "{0} 使用済み", &[&format_pct(pct)]),
                UsageDisplay::Remaining => trf(lang, "残り {0}", &[&format_pct(pct)]),
            })
            .unwrap_or_else(|| "—".into());
        rows.push(metric(
            window.display_label(lang),
            value,
            window.resets_at.as_deref(),
            report.window_pin(&window.id),
        ));
    }
    for balance in &report.balances {
        rows.push(metric(
            balance.display_label(lang),
            balance.amount(false, lang).unwrap_or_else(|| "—".into()),
            balance.resets_at.as_deref(),
            report.balance_pin(&balance.id),
        ));
    }
    for detail in &report.details {
        rows.push(setting_row(
            &detail.label,
            None,
            Some(value_text(
                format!("usage-detail-{}-{}", report.id, detail.id),
                detail.value.clone(),
                t,
            )),
            t,
        ));
    }
    card(format!("usage-report-{}", report.id), rows, t)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rune::{Env, Runtime};

    #[test]
    fn remote_usage_uses_device_preferences_and_isolates_errors() {
        use crate::state::{Page, SettingsSection};
        let mut state = State::default();
        state.page = Page::Settings;
        state.settings_section = SettingsSection::Usage;
        state.connected_hosts = crate::state::sample_connected_hosts();
        state.managed_host = state.connected_hosts[0].server_id.0.clone();
        let manager = state.usage_reports.clone();
        let mut report = manager[0].clone();
        state
            .settings
            .usage
            .card_visibility
            .insert(report.id.clone(), false);
        report.windows[0].remaining_pct = Some(37.);
        state.settings.usage.display_as = UsageDisplay::Remaining;
        let mut rt = Runtime::new(state, crate::view, (1280., 800.), Env::new(true, 1.));
        rt.frame(0.);
        assert!(rt.find("usage-sources-loading").is_some());
        rt.update(|s, _| s.remote_settings.data.usage = Some(Ok(vec![report])));
        rt.frame(0.);
        assert!(rt.find("usage-report-claude:mock").is_some());
        assert!(rt.find("usage-source-toggle-claude:mock").is_none());
        assert!(rt.find("usage-show-in-sidebar").is_none());
        assert!(rt.find("usage-display-used").is_none());
        assert!(
            rt.elements()
                .iter()
                .any(|el| el.text.as_deref() == Some("残り 37%"))
        );
        rt.update(|s, _| s.remote_settings.data.usage = Some(Err("offline".into())));
        rt.frame(0.);
        assert!(rt.find("usage-sources-error").is_some());
        rt.update(|s, _| s.remote_settings.data.usage = Some(Ok(vec![])));
        rt.frame(0.);
        assert!(rt.find("usage-sources-empty").is_some());
        assert_eq!(rt.state.usage_reports, manager);
    }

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
        rt.click("sidebar-usage-row");
        assert!(rt.find("usage-report-claude:mock").is_none());
        assert!(rt.find("usage-report-claude:other").is_some());
    }
}
