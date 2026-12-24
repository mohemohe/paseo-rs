mod account;
mod add;
mod detail;
use super::*;
use crate::state::{HostProviderView, request_host_providers};

pub(super) fn providers_page(
    state: &State,
    t: &Theme,
    kit: &rune_kit::Kit,
    layer: &mut Vec<El>,
) -> El {
    let lang = state.settings.lang();
    if state.provider_settings.adding {
        return add::render(state, t, kit);
    }
    if let Some(id) = &state.provider_settings.selected
        && let Some(Ok(entries)) = &state.host_providers
        && let Some(provider) = entries.iter().find(|entry| entry.id == *id)
    {
        return detail::render(state, provider, t, kit, layer);
    }
    let add_button = row()
        .key("settings-providers-add")
        .role("button")
        .label(tr(lang, "プロバイダーを追加"))
        .focusable(true)
        .center_y()
        .gap(6.0)
        .px(10.0)
        .py(6.0)
        .radius(6.0)
        .fill(t.accent)
        .hover_fill(t.accent)
        .child(icon(&icons::PLUS, metrics::ICON_MD).color(Color::WHITE))
        .child(
            text(tr(lang, "プロバイダーを追加"))
                .font(type_scale::base())
                .color(Color::WHITE),
        )
        .on_press(|s: &mut State| s.provider_settings.open_add());
    let reload = row()
        .key("settings-providers-reload")
        .role("button")
        .label(tr(lang, "再読み込み"))
        .focusable(true)
        .center_y()
        .gap(6.0)
        .px(10.0)
        .py(6.0)
        .radius(6.0)
        .fill(t.surface1)
        .hover_fill(t.interaction_highlight)
        .child(icon(&icons::ROTATE_CW, metrics::ICON_MD).color(t.foreground_muted))
        .child(
            text(tr(lang, "再読み込み"))
                .font(type_scale::base())
                .color(t.foreground),
        )
        .on_press(request_host_providers);
    let content = match &state.host_providers {
        None => {
            value_text("settings-providers-loading", tr(lang, "読み込み中..."), t).role("status")
        }
        Some(Err(error)) => message_row(
            "settings-providers-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ),
        Some(Ok(providers)) if providers.is_empty() => value_text(
            "settings-providers-empty",
            tr(lang, "プロバイダーが見つかりません"),
            t,
        ),
        Some(Ok(providers)) => {
            let mut rows: Vec<El> = providers
                .iter()
                .map(|p| {
                    let id = p.id.clone();
                    provider_row(state, lang, p, t)
                        .focusable(true)
                        .hover_fill(t.interaction_highlight)
                        .on_press(move |s: &mut State| s.provider_settings.select(Some(id.clone())))
                })
                .collect();
            rows.push(
                row()
                    .key("settings-providers-add-row")
                    .role("button")
                    .label(tr(lang, "プロバイダーを追加"))
                    .focusable(true)
                    .w_full()
                    .px(14.0)
                    .py(12.0)
                    .center_y()
                    .gap(8.0)
                    .hover_fill(t.interaction_highlight)
                    .child(icon(&icons::PLUS, metrics::ICON_MD).color(t.foreground_muted))
                    .child(
                        text(tr(lang, "プロバイダーを追加"))
                            .font(type_scale::base())
                            .color(t.foreground_muted),
                    )
                    .on_press(|s: &mut State| s.provider_settings.open_add()),
            );
            card("settings-providers-list", rows, t)
                .role("list")
                .label(tr(lang, "プロバイダー"))
        }
    };
    page("settings-providers", tr(lang, "プロバイダー"), None, t)
        .child(
            row()
                .w_full()
                .justify_end()
                .gap(8.0)
                .mb(12.0)
                .child(add_button)
                .child(reload),
        )
        .children(state.provider_settings.error.as_ref().map(|error| {
            message_row(
                "provider-error".into(),
                error.clone(),
                t.status_danger,
                true,
            )
        }))
        .child(content)
}

fn provider_row(state: &State, lang: Lang, provider: &HostProviderView, t: &Theme) -> El {
    let (status, ink, fill) = match provider.status.as_str() {
        _ if provider.enabled == Some(false) => (tr(lang, "無効"), t.foreground_muted, t.surface2),
        "ready" => (
            tr(lang, "利用可能"),
            t.status_success,
            t.status_success_tint,
        ),
        "loading" => (
            tr(lang, "読み込み中"),
            t.status_warning,
            t.status_warning_tint,
        ),
        "error" => (tr(lang, "エラー"), t.status_danger, t.status_danger_tint),
        _ => (tr(lang, "利用不可"), t.foreground_muted, t.surface2),
    };
    let badge = text(status)
        .key(format!("settings-provider-status-{}", provider.id))
        .font(type_scale::sm_medium())
        .color(ink)
        .px(6.0)
        .radius(4.0)
        .fill(fill);
    let mut details = trf(
        lang,
        "{0} · {1} 件のモデル",
        &[&provider.id, &provider.model_count.to_string()],
    );
    if let Some(enabled) = provider.enabled {
        details.push_str(if enabled {
            tr(lang, " · 有効")
        } else {
            tr(lang, " · 無効")
        });
    }
    if let Some(error) = &provider.error {
        details.push('\n');
        details.push_str(error);
    }
    let glyph = crate::plugin_icons::provider_glyph(
        &provider.id,
        state.settings_target_server_id(),
        metrics::ICON_MD,
        t.foreground,
    );
    row()
        .key(format!("settings-provider-{}", provider.id))
        .role("listitem")
        .label(provider.label.clone())
        .w_full()
        .px(14.0)
        .py(12.0)
        .center_y()
        .gap(10.0)
        .child(glyph)
        .child(
            col()
                .grow(1.0)
                .min_w(0.0)
                .gap(2.0)
                .child(
                    text(provider.label.clone())
                        .font(type_scale::base_medium())
                        .color(t.foreground),
                )
                .child(
                    text(details)
                        .font(type_scale::sm())
                        .color(t.foreground_muted),
                ),
        )
        .child(badge)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeCommand;
    use crate::state::open_settings;
    use std::sync::mpsc;

    #[test]
    fn settings_providers_fetch_on_open_and_reload() {
        let (tx, rx) = mpsc::channel();
        let mut state = State::default();
        open_settings(&mut state);
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "test".into(),
            ..Default::default()
        });
        state.live_mode = true;
        state.bridge_commands = Some(tx);
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.click("settings-nav-providers");
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::FetchHostProviders { .. })
        ));
        assert!(rt.find("settings-providers-loading").is_some());
        rt.click("settings-nav-providers");
        assert!(rx.try_recv().is_err());
        rt.click("settings-providers-reload");
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::FetchHostProviders { .. })
        ));
        assert!(rx.try_recv().is_err());
        rt.click("settings-nav-projects");
        rt.click("settings-nav-providers");
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::FetchHostProviders { .. })
        ));
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn settings_providers_render_mock_list_after_retry() {
        let mut state = State::default();
        open_settings(&mut state);
        state.settings_section = SettingsSection::Providers;
        state.host_providers = Some(Err("ホストが利用できません".into()));
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        assert!(rt.find("settings-providers-error").is_some());
        rt.click("settings-providers-reload");
        assert!(rt.find("settings-provider-status-claude").is_some());
        assert!(rt.find("settings-providers-error").is_none());
    }

    fn detail() -> (rune::Runtime<State>, mpsc::Receiver<BridgeCommand>) {
        let (tx, rx) = mpsc::channel();
        let mut state = State::default();
        crate::scenes::provider_detail_scene(&mut state);
        state.provider_settings.select(None);
        state.live_mode = true;
        state.bridge_commands = Some(tx);
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 1100.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.click("settings-provider-studio");
        assert!(rt.find("provider-detail").is_some());
        (rt, rx)
    }

    fn expect_patch(rx: &mpsc::Receiver<BridgeCommand>, expected: serde_json::Value) {
        let BridgeCommand::PatchHostProviders { server_id, patch } = rx.try_recv().unwrap() else {
            panic!("expected provider patch")
        };
        assert_eq!(server_id, "demo");
        assert_eq!(serde_json::to_value(patch).unwrap(), expected);
    }

    #[test]
    fn providers_detail_toggle_and_refresh() {
        let (mut rt, rx) = detail();
        rt.click("provider-enabled");
        expect_patch(
            &rx,
            serde_json::json!({"providers":{"studio":{"enabled":false}}}),
        );
        let (mut rt, rx) = detail();
        rt.click("provider-refresh");
        assert_eq!(
            rx.try_recv().unwrap(),
            BridgeCommand::RefreshHostProvider {
                server_id: "demo".into(),
                provider: "studio".into()
            }
        );
        rt.click("provider-back");
        assert!(rt.find("settings-providers-list").is_some());
    }

    #[test]
    fn providers_custom_model_arrays() {
        let (mut rt, rx) = detail();
        rt.click("add-model");
        assert!(rx.try_recv().is_err());
        rt.update(|s, _| s.provider_settings.model_id = rune::TextEdit::new(" studio/preview "));
        rt.frame(0.0);
        rt.click("add-model");
        assert!(rx.try_recv().is_err());
        rt.update(|s, _| {
            s.provider_settings.model_id = rune::TextEdit::new(" new ");
            s.provider_settings.model_label = rune::TextEdit::new(" New model ");
        });
        rt.frame(0.0);
        rt.click("add-model");
        expect_patch(
            &rx,
            serde_json::json!({"providers":{"studio":{"additionalModels":[{"id":"studio/preview","label":"Preview"},{"id":"new","label":"New model"}]}}}),
        );
        let (mut rt, rx) = detail();
        rt.click("delete-model-studio/preview");
        expect_patch(
            &rx,
            serde_json::json!({"providers":{"studio":{"additionalModels":[]}}}),
        );
    }

    #[test]
    fn providers_shown_models_and_reset() {
        let (mut rt, rx) = detail();
        rt.click("show-model-pro");
        expect_patch(
            &rx,
            serde_json::json!({"providers":{"studio":{"shownModels":["fast","pro"]}}}),
        );
        let (mut rt, rx) = detail();
        rt.click("provider-reset");
        expect_patch(
            &rx,
            serde_json::json!({"providers":{"studio":{"shownModels":[]}}}),
        );
    }

    #[test]
    fn providers_remove_requires_confirmation() {
        let (mut rt, rx) = detail();
        rt.click("provider-remove");
        assert!(rx.try_recv().is_err());
        rt.click("provider-cancel");
        assert!(rx.try_recv().is_err());
        rt.click("provider-remove");
        rt.click("provider-confirm");
        expect_patch(&rx, serde_json::json!({"removeProviders":["studio"]}));
    }

    #[test]
    fn providers_detail_visibility() {
        let (mut rt, _) = detail();
        rt.update(|s, _| s.server_info.as_mut().unwrap().features.clear());
        rt.frame(0.0);
        assert!(rt.find("provider-remove").is_none());
        assert!(rt.find("provider-models").is_none());
        assert!(rt.find("provider-custom").is_some());
        let (mut rt, _) = detail();
        for status in ["error", "unavailable", "not-installed"] {
            rt.update(|s, _| {
                s.host_providers.as_mut().unwrap().as_mut().unwrap()[0].status = status.into()
            });
            rt.frame(0.0);
            assert!(rt.find("provider-models").is_none());
            assert_eq!(rt.find("provider-custom").is_some(), status == "error");
        }
        rt.update(|s, _| {
            let p = &mut s.host_providers.as_mut().unwrap().as_mut().unwrap()[0];
            p.status = "ready".into();
            p.enabled = Some(false);
            p.source = None;
        });
        rt.frame(0.0);
        assert!(rt.find("provider-custom").is_none());
        assert!(rt.find("provider-models").is_none());
        assert!(rt.find("provider-remove").is_none());
    }

    fn add_view(features: &[&str]) -> (rune::Runtime<State>, mpsc::Receiver<BridgeCommand>) {
        let (tx, rx) = mpsc::channel();
        let mut state = State::default();
        open_settings(&mut state);
        state.settings_section = SettingsSection::Providers;
        state.server_info = Some(crate::state::ServerInfoView {
            server_id: "demo".into(),
            features: features.iter().map(|s| (*s).to_owned()).collect(),
            ..Default::default()
        });
        state.host_providers = Some(Ok(vec![HostProviderView {
            id: "claude".into(),
            label: "Claude".into(),
            status: "ready".into(),
            enabled: Some(true),
            error: None,
            model_count: 1,
            models: vec![("sonnet".into(), "Sonnet".into())],
            source: Some("builtin".into()),
            description: None,
            authentication: None,
        }]));
        state.live_mode = true;
        state.bridge_commands = Some(tx);
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 1400.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.click("settings-providers-add");
        assert!(rt.find("provider-add").is_some());
        (rt, rx)
    }

    #[test]
    fn providers_add_from_catalog_respects_bundled_feature() {
        let (mut rt, rx) = add_view(&["fxProvider"]);
        rt.click("provider-add-catalog-fx");
        expect_patch(
            &rx,
            serde_json::json!({"providers":{"fx":{"enabled":true}}}),
        );

        let (mut rt, rx) = add_view(&[]);
        rt.click("provider-add-catalog-gemini");
        let BridgeCommand::PatchHostProviders { patch, .. } = rx.try_recv().unwrap() else {
            panic!("expected patch");
        };
        let v = serde_json::to_value(patch).unwrap();
        assert_eq!(v["providers"]["gemini"]["extends"], "acp");
        assert_eq!(v["providers"]["gemini"]["label"], "Gemini CLI");
    }
}
