use super::*;
use crate::state::{HostProviderView, request_host_providers};

pub(super) fn providers_page(state: &State, t: &Theme) -> El {
    let reload = row()
        .key("settings-providers-reload")
        .role("button")
        .label("再読み込み")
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
            text("再読み込み")
                .font(type_scale::base())
                .color(t.foreground),
        )
        .on_press(request_host_providers);
    let content = match &state.host_providers {
        None => value_text("settings-providers-loading", "読み込み中...", t).role("status"),
        Some(Err(error)) => message_row(
            "settings-providers-error".into(),
            error.clone(),
            t.status_danger,
            true,
        ),
        Some(Ok(providers)) if providers.is_empty() => value_text(
            "settings-providers-empty",
            "プロバイダーが見つかりません",
            t,
        ),
        Some(Ok(providers)) => card(
            "settings-providers-list",
            providers.iter().map(|p| provider_row(p, t)).collect(),
            t,
        )
        .role("list")
        .label("プロバイダー"),
    };
    page("settings-providers", "プロバイダー", None, t)
        .child(row().w_full().justify_end().mb(12.0).child(reload))
        .child(content)
}

fn provider_row(provider: &HostProviderView, t: &Theme) -> El {
    let (status, ink, fill) = match provider.status.as_str() {
        "ready" => ("利用可能", t.status_success, t.status_success_tint),
        "loading" => ("読み込み中", t.status_warning, t.status_warning_tint),
        "error" => ("エラー", t.status_danger, t.status_danger_tint),
        _ => ("利用不可", t.foreground_muted, t.surface2),
    };
    let badge = text(status)
        .key(format!("settings-provider-status-{}", provider.id))
        .font(type_scale::sm_medium())
        .color(ink)
        .px(6.0)
        .radius(4.0)
        .fill(fill);
    let mut details = format!("{} · {}つのモデル", provider.id, provider.model_count);
    if let Some(enabled) = provider.enabled {
        details.push_str(if enabled { " · 有効" } else { " · 無効" });
    }
    if let Some(error) = &provider.error {
        details.push('\n');
        details.push_str(error);
    }
    setting_row(&provider.label, Some(details), Some(badge), t)
        .key(format!("settings-provider-{}", provider.id))
        .role("listitem")
        .label(provider.label.clone())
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
            Ok(BridgeCommand::FetchHostProviders)
        ));
        assert!(rt.find("settings-providers-loading").is_some());
        rt.click("settings-nav-providers");
        assert!(rx.try_recv().is_err());
        rt.click("settings-providers-reload");
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::FetchHostProviders)
        ));
        assert!(rx.try_recv().is_err());
        rt.click("settings-nav-projects");
        rt.click("settings-nav-providers");
        assert!(matches!(
            rx.try_recv(),
            Ok(BridgeCommand::FetchHostProviders)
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
}
