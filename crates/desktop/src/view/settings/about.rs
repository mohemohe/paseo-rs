use super::*;
use crate::preferences::UpdateMode;
use crate::pull_request::now_millis;
use crate::sidebar_actions::{DISCORD_URL, GITHUB_ISSUE_URL, open_help_link};
use crate::updates::flow::{self, CheckStatus, Stage};

pub(super) fn about_page(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let link = |key: &str, title: &str, url: &'static str| {
        row()
            .w_full()
            .key(key.to_owned())
            .role("link")
            .label(title.to_owned())
            .focusable(true)
            .padding(16.0)
            .radius(6.)
            .hover_fill(t.surface_hover)
            .child(
                text(title.to_owned())
                    .color(t.accent)
                    .font(type_scale::base()),
            )
            .on_press(move |state: &mut State| open_help_link(state, url))
    };
    page("settings-about", tr(lang, "アプリ情報"), None, t)
        .child(
            section("settings-about-section", tr(lang, "このデバイス"), t).child(card(
                "settings-about-card",
                vec![
                    setting_row(
                        tr(lang, "アプリバージョン"),
                        None,
                        Some(value_text(
                            "settings-app-version",
                            env!("CARGO_PKG_VERSION"),
                            t,
                        )),
                        t,
                    ),
                    update_mode_row(state, t),
                    update_row(state, t),
                ],
                t,
            )),
        )
        .child(
            section("settings-community", tr(lang, "コミュニティ"), t).child(card(
                "settings-community-card",
                vec![
                    link("settings-github", "GitHub", GITHUB_ISSUE_URL),
                    link("settings-discord", "Discord", DISCORD_URL),
                ],
                t,
            )),
        )
}

fn update_mode_row(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let title = tr(lang, "自動更新");
    let mode = state.settings.update_mode;
    let hint = match mode {
        UpdateMode::Automatic => "バックグラウンドで更新を確認してダウンロードします",
        UpdateMode::Notify => "更新を確認しますが、選択したときだけダウンロードします",
        UpdateMode::Off => "自動で更新を確認しません。「確認」をクリックしたときだけ確認します",
    };
    let choices = chat::segments(
        "settings-update-mode",
        title,
        mode,
        [
            (UpdateMode::Automatic, "automatic", tr(lang, "自動")),
            (UpdateMode::Notify, "notify", tr(lang, "通知のみ")),
            (UpdateMode::Off, "off", tr(lang, "オフ")),
        ],
        flow::set_mode,
        t,
    );
    setting_row(title, Some(tr(lang, hint).to_owned()), Some(choices), t)
}

fn update_row(state: &State, t: &Theme) -> El {
    let lang = state.settings.lang();
    let update = &state.update;
    let checking = update.status == CheckStatus::Checking;
    let check = tr(lang, if checking { "確認中..." } else { "確認" });
    let mut buttons = row().gap(8.).center_y();
    buttons.push_child(action_button(
        "settings-update-check",
        check,
        check,
        !checking && !update.busy(),
        t.surface3,
        t.foreground,
        |state, _| flow::check_now(state),
    ));
    if let Some(available) = &update.available {
        let version = format!("v{}", available.version);
        let label = match &update.stage {
            Stage::Available => trf(lang, "{0} をダウンロード", &[&version]),
            Stage::Downloading(_) => tr(lang, "ダウンロード中...").to_owned(),
            Stage::Ready(_) => trf(lang, "{0} に更新", &[&version]),
            Stage::Installing => tr(lang, "インストール中...").to_owned(),
            Stage::Installed => tr(lang, "再起動").to_owned(),
            Stage::Failed(_) => tr(lang, "再試行").to_owned(),
        };
        buttons.push_child(action_button(
            "settings-update-install",
            label.clone(),
            label,
            !update.busy(),
            t.accent,
            t.accent_foreground,
            flow::act,
        ));
    }
    let mut hint = update_status(state);
    let ended = !checking
        && !matches!(update.status, CheckStatus::Failed(_))
        && !matches!(
            update.stage,
            Stage::Failed(_) | Stage::Installing | Stage::Installed
        );
    if let Some(at) = update.last_checked.filter(|_| ended) {
        let time = crate::locale_time::format_prompt_timestamp(at, now_millis());
        let status = hint.trim_end_matches(['。', '.']);
        hint = trf(lang, "{0}。最終確認: {1}。", &[status, &time]);
    }
    let restarts = matches!(
        update.stage,
        Stage::Available | Stage::Ready(_) | Stage::Installed
    );
    if restarts
        && update
            .available
            .as_ref()
            .is_some_and(|update| update.install.is_some())
    {
        hint.push('\n');
        hint.push_str(tr(lang, crate::view::update::RESTART_WARNING));
    }
    setting_row(tr(lang, "アプリの更新"), Some(hint), Some(buttons), t)
}

fn update_status(state: &State) -> String {
    let lang = state.settings.lang();
    let update = &state.update;
    match (&update.status, &update.available) {
        (CheckStatus::Checking, _) => tr(lang, "アプリの更新を確認中...").to_owned(),
        (CheckStatus::Failed(error), _) => error.clone(),
        (_, Some(available)) => {
            let version = format!("v{}", available.version);
            match &update.stage {
                Stage::Available => trf(lang, "利用可能な更新: {0}", &[&version]),
                Stage::Downloading(percent) => trf(
                    lang,
                    "{0} をダウンロード中... {1}%",
                    &[&version, &percent.to_string()],
                ),
                Stage::Ready(_) => trf(lang, "更新の準備ができました: {0}", &[&version]),
                Stage::Installing => tr(lang, "インストールして再起動中...").to_owned(),
                Stage::Installed => tr(
                    lang,
                    "アプリの更新をインストールしました。再起動が必要です。",
                )
                .to_owned(),
                Stage::Failed(error) => error.clone(),
            }
        }
        (CheckStatus::UpToDate, None) => tr(lang, "アプリは最新です。").to_owned(),
        (CheckStatus::NotChecked, None) => {
            tr(lang, "更新ステータスはまだ確認されていません。").to_owned()
        }
    }
}
