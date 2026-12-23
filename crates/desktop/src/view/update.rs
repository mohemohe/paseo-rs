//! The sidebar's notice of a newer release (upstream `update-callout-source.tsx`).

use rune::{Color, El, col, el, icon, row, text};

use super::sidebar::meter;
use crate::i18n::{tr, trf};
use crate::icons;
use crate::sidebar_actions::open_help_link;
use crate::state::State;
use crate::theme::{Theme, metrics, type_scale};
use crate::updates::flow::{self, Stage};

/// Shown wherever a button leads to a restart.
pub(super) const RESTART_WARNING: &str =
    "アプリを更新すると、実行中のエージェントが停止しターミナルセッションが閉じられます。";

/// The release for a build that cannot install it: selecting the row opens its page.
pub(super) fn release_row(state: &State, t: &Theme) -> Option<El> {
    let update = state.update.available.as_ref()?;
    if update.install.is_some() {
        return None;
    }
    let version = format!("v{}", update.version);
    let label = trf(
        state.settings.lang(),
        "バージョン {0} が利用可能です",
        &[&version],
    );
    Some(
        row()
            .key("sidebar-update")
            .role("button")
            .label(label.clone())
            .help(label)
            .focusable(true)
            .w_full()
            .min_h(28.0)
            .px(8.0)
            .py(4.0)
            .gap(8.0)
            .center_y()
            .radius(8.0)
            .clip_rounded(8.0)
            .hover_fill(t.surface_sidebar_hover)
            .on_press_tx(flow::act)
            .child(icon(&icons::DOWNLOAD, metrics::ICON_SM).color(t.accent))
            .child(text(version).font(type_scale::sm()).color(t.foreground)),
    )
}

/// The release for a build that installs it.
pub(super) fn callout(state: &State, t: &Theme) -> Option<El> {
    let update = &state.update;
    let available = update.available.as_ref()?;
    if available.install.is_none() || !update.shows_callout() {
        return None;
    }
    let lang = state.settings.lang();
    let version = format!("v{}", available.version);
    let paragraph = |message: String| {
        text(message)
            .font(type_scale::sm())
            .color(t.foreground_muted)
            .w_full()
            .wrap()
    };
    let warning = || paragraph(tr(lang, RESTART_WARNING).to_owned());
    let (title, action, description) = match &update.stage {
        Stage::Available => (
            "更新が利用可能",
            "ダウンロード",
            col()
                .child(paragraph(trf(
                    lang,
                    "{0} をダウンロードできます。",
                    &[&version],
                )))
                .child(warning()),
        ),
        Stage::Installed => (
            "更新が利用可能",
            "再起動",
            col()
                .child(paragraph(
                    tr(
                        lang,
                        "アプリの更新をインストールしました。再起動が必要です。",
                    )
                    .to_owned(),
                ))
                .child(warning()),
        ),
        Stage::Ready(_) => (
            "更新が利用可能",
            "更新して再起動",
            col()
                .child(paragraph(trf(
                    lang,
                    "{0} のインストール準備ができました。",
                    &[&version],
                )))
                .child(warning()),
        ),
        Stage::Downloading(percent) => (
            "更新をダウンロード中",
            "ダウンロード中...",
            col()
                .child(paragraph(trf(
                    lang,
                    "{0} をダウンロード中... {1}%",
                    &[&version, &percent.to_string()],
                )))
                .child(meter(f64::from(*percent), t.accent, t).w_full()),
        ),
        Stage::Installing => (
            "更新をインストール中",
            "インストール中...",
            col().child(paragraph(
                tr(lang, "インストールして再起動中...").to_owned(),
            )),
        ),
        Stage::Failed(error) => (
            "アプリの更新に失敗しました",
            "再試行",
            col().child(paragraph(error.clone())),
        ),
    };
    let gift = matches!(
        update.stage,
        Stage::Available | Stage::Ready(_) | Stage::Installed
    );
    let failed = matches!(update.stage, Stage::Failed(_));
    let mut header = row().w_full().gap(8.0).center_y();
    if gift {
        header.push_child(icon(&icons::GIFT, metrics::ICON_SM).color(t.foreground_muted));
    }
    let close = tr(lang, "閉じる");
    header = header
        .child(
            text(tr(lang, title))
                .font(type_scale::base())
                .color(t.foreground)
                .grow(1.0)
                .shrink()
                .min_w(0.0)
                .wrap(),
        )
        .child(
            el().key("update-callout-dismiss")
                .role("button")
                .label(close)
                .help(close)
                .focusable(true)
                .size(14.0, 14.0)
                .center()
                .hover_group()
                .on_press(|state: &mut State| state.update.dismissed = state.update.callout_key())
                .child(
                    icon(&icons::X, 14.0)
                        .color(t.foreground_muted)
                        .group_color(t.foreground),
                ),
        );
    let url = available.url.clone();
    let busy = update.busy();
    let mut act = button(
        "update-callout-action",
        tr(lang, action),
        t.surface0,
        t.foreground,
        t.foreground,
    )
    .disabled(busy);
    act = if busy {
        act.opacity(0.5)
    } else {
        act.on_press_tx(flow::act)
    };
    Some(
        col()
            .key("update-callout")
            .role("alert")
            .label(tr(lang, title))
            .w_full()
            .px(16.0)
            .py(12.0)
            .gap(8.0)
            .border_sides(
                [1.0, 0.0, 0.0, 0.0],
                if failed { t.destructive } else { t.border },
            )
            .child(header)
            .child(description.w_full().gap(8.0))
            .child(
                row()
                    .w_full()
                    .gap(8.0)
                    .pt(8.0)
                    .child(
                        button(
                            "update-callout-changes",
                            tr(lang, "新機能"),
                            t.foreground,
                            Color::TRANSPARENT,
                            t.border,
                        )
                        .on_press(move |state: &mut State| open_help_link(state, &url)),
                    )
                    .child(act),
            ),
    )
}

fn button(key: &str, label: &str, ink: Color, fill: Color, border: Color) -> El {
    el().key(key)
        .role("button")
        .label(label.to_owned())
        .focusable(true)
        .grow(1.0)
        .shrink()
        .min_w(0.0)
        .py(8.0)
        .px(12.0)
        .center()
        .radius(6.0)
        .fill(fill)
        .border(1.0, border)
        .child(
            text(label.to_owned())
                .font(type_scale::sm_medium())
                .color(ink)
                .truncate(),
        )
}
