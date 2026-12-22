//! Client-plugin execution consent modal (upstream `PluginExecutionApprovalSheet`).
//!
//! Mounted once at the app root so installing or loading a client plugin with no saved decision
//! prompts from any screen. The queue, answer, and dismiss semantics live on `State` and mirror
//! upstream `PluginExecutionApprovals`.

use crate::i18n::{Lang, tr, tr_en};
use crate::state::State;
use crate::theme::{Theme, type_scale};
use rune::{Color, El, col, el, row, text};
use rune_kit::{Kit, headless::Dialog};

pub(super) fn overlay(state: &State, t: &Theme, _kit: &Kit, layer: &mut Vec<El>) {
    let Some(request) = state.plugin_approval_request() else {
        return;
    };
    let lang = state.settings.lang();
    let title = tr(lang, "このアプリでプラグインを許可しますか？");
    let description = tr(
        lang,
        "このプラグインは Paseo 内で分離されずにコードを実行し、接続中のホストにアクセスできます。信頼できるプラグインのみ許可してください。",
    );
    let plugin_label = tr_en(lang, "プラグイン", "Plugin");
    let host_label = tr(lang, "ホスト");
    let plugin_value = plugin_identity(state, &request.plugin_id);
    let host_value = host_identity(state, &request.server_id);
    let decline_label = tr_en(lang, "許可しない", "Don't allow");
    let allow_label = tr(lang, "許可");
    let close_label = tr(lang, "閉じる");
    let request_id = request.id;
    let progress = state.plugin_approval_progress().map(|(step, total)| {
        if lang == Lang::En {
            format!("{step} of {total}")
        } else {
            format!("{step} / {total}")
        }
    });

    let mut header = row()
        .w_full()
        .min_h(64.0)
        .px(24.0)
        .py(16.0)
        .gap(8.0)
        .center_y()
        .child(
            text(title)
                .key("plugin-execution-approval-title")
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .font(type_scale::base_medium())
                .color(t.foreground)
                .truncate(),
        );
    if let Some(progress) = progress {
        header = header.child(
            text(progress)
                .key("plugin-execution-approval-progress")
                .font(type_scale::sm())
                .color(t.foreground_muted),
        );
    }
    header = header.child(
        super::icon_button(
            "plugin-execution-approval-close",
            &crate::icons::X,
            close_label,
            28.0,
            16.0,
            t.foreground_muted,
            t,
        )
        .on_press(State::dismiss_plugin_approvals),
    );

    let card = col()
        .key("plugin-execution-approval-card")
        .w_full()
        .radius(8.0)
        .fill(t.surface1)
        .border(1.0, t.border)
        .clip_rounded(8.0)
        .child(detail_row(
            plugin_label,
            plugin_value,
            "plugin-execution-approval-plugin",
            t,
        ))
        .child(
            detail_row(host_label, host_value, "plugin-execution-approval-host", t)
                .border_sides([1.0, 0.0, 0.0, 0.0], t.border),
        );

    let actions = row()
        .w_full()
        .mt(16.0)
        .gap(8.0)
        .child(dialog_button(
            "plugin-execution-approval-decline",
            decline_label,
            t.surface3,
            t.foreground,
            move |s: &mut State| s.answer_plugin_approval(request_id, false),
        ))
        .child(dialog_button(
            "plugin-execution-approval-allow",
            allow_label,
            t.accent,
            t.accent_foreground,
            move |s: &mut State| s.answer_plugin_approval(request_id, true),
        ));

    let panel = col()
        .w_full()
        .max_w(520.0)
        .shrink()
        .min_h(0.0)
        .fill(t.surface0)
        .border(1.0, t.border_accent)
        .radius(12.0)
        .clip_rounded(12.0)
        .child(header)
        .child(
            col()
                .w_full()
                .px(24.0)
                .pb(24.0)
                .gap(16.0)
                .child(
                    text(description)
                        .key("plugin-execution-approval-description")
                        .w_full()
                        .wrap()
                        .font(type_scale::base())
                        .color(t.foreground_muted),
                )
                .child(card)
                .child(actions),
        );

    Dialog::new("plugin-execution-approval")
        .open(true)
        .label(title)
        .description(description)
        .scrim(el().fill(Color::BLACK).opacity(0.55))
        .layer_box(col().padding(16.0).center())
        .content(panel)
        .on_close(|s: &mut State| s.dismiss_plugin_approvals())
        .build(layer);
}

fn plugin_identity(state: &State, plugin_id: &str) -> String {
    let display = state
        .plugins
        .iter()
        .find(|plugin| plugin.id == plugin_id)
        .map(|plugin| plugin.title.trim())
        .filter(|title| !title.is_empty())
        .unwrap_or(plugin_id);
    if display == plugin_id {
        plugin_id.to_owned()
    } else {
        format!("{display} ({plugin_id})")
    }
}

fn host_identity(state: &State, server_id: &str) -> String {
    let label = crate::state::host_label_for(state, server_id);
    if label == server_id {
        server_id.to_owned()
    } else {
        format!("{label} ({server_id})")
    }
}

fn detail_row(label: &str, value: String, value_key: &str, t: &Theme) -> El {
    row()
        .w_full()
        .min_h(52.0)
        .padding(16.0)
        .gap(12.0)
        .center_y()
        .child(
            col()
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .gap(4.0)
                .child(
                    text(label.to_owned())
                        .font(type_scale::base())
                        .color(t.foreground)
                        .w_full()
                        .wrap(),
                )
                .child(
                    text(value)
                        .key(value_key.to_owned())
                        .font(type_scale::sm())
                        .color(t.foreground_muted)
                        .w_full()
                        .truncate(),
                ),
        )
}

fn dialog_button(
    key: &str,
    label: &str,
    fill: Color,
    ink: Color,
    press: impl Fn(&mut State) + 'static,
) -> El {
    row()
        .key(key.to_owned())
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .h(32.0)
        .radius(16.0)
        .center()
        .fill(fill)
        .border(1.0, fill)
        .child(
            text(label.to_owned())
                .font(type_scale::base_medium())
                .color(ink),
        )
        .on_press(press)
}
