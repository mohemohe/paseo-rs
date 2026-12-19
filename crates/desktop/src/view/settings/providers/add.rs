use super::*;
use crate::acp_provider_catalog::{
    AcpProviderCatalogEntry, build_acp_provider_config_patch, search_catalog,
};
use crate::bridge::BridgeCommand;
use crate::state::send_host_command;
use crate::view::action_button;
use rune_kit::{Kit, TextInput};
use serde_json::Value;

fn send_patch(state: &mut State, provider_id: String, value: Value) {
    let lang = state.settings.lang();
    if state.settings_target_server_id().is_none() || !state.settings_online() {
        state.provider_settings.error = Some(tr(lang, "ホストが利用できません").into());
        return;
    }
    if state.provider_settings.busy {
        return;
    }
    let server_id = state
        .settings_target_server_id()
        .unwrap_or_default()
        .to_owned();
    let patch = match serde_json::from_value(value) {
        Ok(patch) => patch,
        Err(error) => {
            state.provider_settings.error = Some(error.to_string());
            return;
        }
    };
    state.provider_settings.error = None;
    state.provider_settings.adding_provider_id = Some(provider_id);
    let sent = send_host_command(
        state,
        BridgeCommand::PatchHostProviders { server_id, patch },
    );
    state.provider_settings.busy = sent;
    if !sent {
        state.provider_settings.adding_provider_id = None;
        state.provider_settings.error = Some(tr(lang, "ホストが利用できません").into());
    }
}

pub(super) fn render(state: &State, t: &Theme, kit: &Kit) -> El {
    let lang = state.settings.lang();
    let settings = &state.provider_settings;
    page("provider-add", tr(lang, "プロバイダーを追加"), None, t)
        .gap(12.0)
        .child(row().w_full().justify_between().child(action_button(
            "provider-add-back",
            tr(lang, "← プロバイダー"),
            tr(lang, "プロバイダーに戻る"),
            true,
            t.surface1,
            t.foreground,
            |s, _| s.provider_settings.close_add(),
        )))
        .children(settings.error.as_ref().map(|e| {
            message_row(
                "provider-add-error".into(),
                e.clone(),
                t.status_danger,
                true,
            )
        }))
        .child(render_catalog(state, t, kit))
}

fn render_catalog(state: &State, t: &Theme, kit: &Kit) -> El {
    let lang = state.settings.lang();
    let settings = &state.provider_settings;
    let search = TextInput::new(&settings.catalog_search)
        .placeholder(tr(lang, "プロバイダーを検索"))
        .label(tr(lang, "プロバイダーを検索"))
        .on_edit(|s: &mut State| &mut s.provider_settings.catalog_search)
        .build(kit)
        .key("provider-add-search")
        .w_full();
    let entries = search_catalog(&settings.catalog_search.text);
    let rows: Vec<El> = entries
        .into_iter()
        .map(|entry| render_catalog_row(state, lang, entry, t))
        .collect();
    col().w_full().gap(10.0).child(search).child(
        card("provider-add-catalog-list", rows, t)
            .role("list")
            .label(tr(lang, "カタログ")),
    )
}

fn render_catalog_row(
    state: &State,
    lang: Lang,
    entry: &'static AcpProviderCatalogEntry,
    t: &Theme,
) -> El {
    let already_added = state
        .host_providers
        .as_ref()
        .and_then(|res| res.as_ref().ok())
        .is_some_and(|list| {
            list.iter()
                .any(|p| p.id == entry.id && p.enabled != Some(false))
        });
    let glyph = crate::plugin_icons::provider_glyph(
        entry.id,
        state.settings_target_server_id(),
        metrics::ICON_MD,
        t.foreground,
    );
    let action = if already_added {
        text(tr(lang, "追加済み"))
            .font(type_scale::sm_medium())
            .color(t.foreground_muted)
            .px(8.0)
            .py(4.0)
            .radius(4.0)
            .fill(t.surface2)
    } else {
        action_button(
            format!("provider-add-catalog-{}", entry.id),
            tr(lang, "追加"),
            tr(lang, "追加"),
            !state.provider_settings.busy,
            t.surface3,
            t.foreground,
            move |s, _| {
                let patch =
                    build_acp_provider_config_patch(entry, |feature| s.settings_supports(feature));
                match patch {
                    Ok(value) => send_patch(s, entry.id.to_owned(), value),
                    Err(error) => s.provider_settings.error = Some(error),
                }
            },
        )
    };
    row()
        .key(format!("provider-catalog-row-{}", entry.id))
        .role("listitem")
        .label(entry.title)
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
                    text(format!("{} ({})", entry.title, entry.id))
                        .font(type_scale::base_medium())
                        .color(t.foreground),
                )
                .child(
                    text(entry.description)
                        .font(type_scale::sm())
                        .color(t.foreground_muted),
                ),
        )
        .child(action)
}
