use super::{action_button, icon_button};
use crate::preferences::ONBOARDING_KEY;
use crate::state::{Onboarding, State, request_host_providers};
use crate::theme::{Theme, type_scale};
use rune::{Color, El, ScrollSpec, col, el, row, text};
use rune_kit::{Dialog, Kit};

fn complete(state: &mut State) {
    state.prefs.set(
        ONBOARDING_KEY,
        serde_json::json!({"completedAt": iso8601_now()}),
    );
    state.onboarding = Onboarding::Hidden;
}

fn advance(state: &mut State) {
    match state.onboarding {
        Onboarding::Appearance => providers(state),
        Onboarding::Providers => state.onboarding = Onboarding::Projects,
        Onboarding::Projects => complete(state),
        _ => {}
    }
}

fn providers(state: &mut State) {
    state.onboarding = Onboarding::Providers;
    request_host_providers(state);
}

pub(super) fn overlay(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    use Onboarding::*;
    let step = state.onboarding;
    let (title, description, content) = match step {
        Pending | Hidden => return,
        Appearance => (
            "Paseo へようこそ",
            "まずは外観を選びましょう",
            theme_picker(state, t),
        ),
        Providers => (
            "プロバイダー",
            "Paseo はこのコンピューターにインストール済みのエージェント CLI を使います",
            provider_list(state, t),
        ),
        Projects => (
            "プロジェクトを追加",
            "エージェントにどこで作業させますか",
            project_list(state, t),
        ),
    };
    let rail = col()
        .w(178.0)
        .h_full()
        .padding(16.0)
        .gap(8.0)
        .fill(t.surface_sidebar)
        .child(text("Paseo").font(type_scale::xl()).color(t.foreground))
        .children(
            [
                (Appearance, "外観"),
                (Providers, "プロバイダー"),
                (Projects, "プロジェクト"),
            ]
            .into_iter()
            .map(|(item, label)| {
                let active = item == step;
                el().w_full()
                    .padding(10.0)
                    .radius(8.0)
                    .fill(if active {
                        t.surface_selected
                    } else {
                        Color::TRANSPARENT
                    })
                    .child(
                        text(label)
                            .font(type_scale::base_medium())
                            .color(if active {
                                t.foreground
                            } else {
                                t.foreground_muted
                            }),
                    )
            }),
        );
    let body = col()
        .grow(1.0)
        .min_w(0.0)
        .padding(24.0)
        .gap(14.0)
        .child(
            row()
                .w_full()
                .child(
                    text(title)
                        .grow(1.0)
                        .font(type_scale::xl())
                        .color(t.foreground),
                )
                .child(
                    icon_button(
                        "onboarding-close",
                        &crate::icons::X,
                        "閉じる",
                        28.0,
                        16.0,
                        t.foreground_muted,
                        t,
                    )
                    .on_press(complete),
                ),
        )
        .child(
            text(description)
                .w_full()
                .wrap()
                .font(type_scale::base())
                .color(t.foreground_muted),
        )
        .child(
            col()
                .key("onboarding-content")
                .w_full()
                .grow(1.0)
                .min_h(0.0)
                .scroll(ScrollSpec::default())
                .child(content),
        );
    let next = if step == Projects {
        "完了"
    } else {
        "続ける"
    };
    let footer = row()
        .w_full()
        .gap(8.0)
        .padding(12.0)
        .child(action_button(
            "onboarding-skip",
            "セットアップをスキップ",
            "セットアップをスキップ",
            true,
            Color::TRANSPARENT,
            t.foreground_muted,
            |state, _| complete(state),
        ))
        .child(el().grow(1.0))
        .children((step != Appearance).then(|| {
            action_button(
                "onboarding-back",
                "戻る",
                "戻る",
                true,
                t.surface2,
                t.foreground,
                |state, _| {
                    if state.onboarding == Onboarding::Projects {
                        providers(state)
                    } else {
                        state.onboarding = Onboarding::Appearance
                    }
                },
            )
        }))
        .child(action_button(
            "onboarding-next",
            next,
            next,
            true,
            t.accent,
            t.accent_foreground,
            |state, _| advance(state),
        ));
    Dialog::new("onboarding", "Paseo")
        .open(true)
        .width(720.0)
        .fit()
        .header(false)
        .child(row().w_full().h(330.0).child(rail).child(body))
        .footer(footer)
        .on_close(complete)
        .build(kit, layer);
}

fn theme_picker(state: &State, t: &Theme) -> El {
    use crate::state::{ThemePreference::*, set_theme_preference};
    row()
        .key("onboarding-theme")
        .role("radiogroup")
        .label("テーマ")
        .padding(2.0)
        .gap(2.0)
        .radius(8.0)
        .fill(t.surface2)
        .children(
            [
                (System, "system", "システム"),
                (Light, "light", "ライト"),
                (Dark, "dark", "ダーク"),
            ]
            .into_iter()
            .map(|(choice, key, label)| {
                let active = state.theme_preference == choice;
                el().key(format!("onboarding-theme-{key}"))
                    .role("radio")
                    .label(label)
                    .checked(active)
                    .focusable(true)
                    .min_h(28.0)
                    .px(12.0)
                    .center()
                    .radius(6.0)
                    .fill(if active {
                        t.surface3
                    } else {
                        Color::TRANSPARENT
                    })
                    .hover_fill(t.surface_hover)
                    .child(
                        text(label)
                            .font(type_scale::sm_medium())
                            .color(t.foreground),
                    )
                    .on_press(move |state: &mut State| set_theme_preference(state, choice))
            }),
        )
}

fn entry(label: &str, detail: &str, t: &Theme) -> El {
    row()
        .w_full()
        .padding(10.0)
        .gap(10.0)
        .radius(8.0)
        .fill(t.surface2)
        .child(
            text(label.to_owned())
                .grow(1.0)
                .font(type_scale::base_medium())
                .color(t.foreground),
        )
        .child(
            text(detail.to_owned())
                .font(type_scale::sm_medium())
                .color(t.foreground_muted),
        )
}

fn provider_list(state: &State, t: &Theme) -> El {
    let list = col().key("onboarding-providers").w_full().gap(6.0);
    let message = match &state.host_providers {
        None => "読み込み中…",
        Some(Err(error)) => error.as_str(),
        Some(Ok(items)) if items.is_empty() => "プロバイダーが見つかりません",
        Some(Ok(items)) => {
            return list.children(items.iter().map(|p| {
                let status = match p.status.as_str() {
                    "ready" => "利用可能",
                    "loading" => "読み込み中",
                    "error" => "エラー",
                    _ => "利用不可",
                };
                entry(&p.label, status, t)
            }));
        }
    };
    list.child(
        text(message.to_owned())
            .w_full()
            .wrap()
            .color(t.foreground_muted),
    )
}

fn project_list(state: &State, t: &Theme) -> El {
    col()
        .key("onboarding-projects")
        .w_full()
        .gap(6.0)
        .child(action_button(
            "onboarding-add",
            "プロジェクトを追加",
            "プロジェクトを追加",
            true,
            t.surface2,
            t.foreground,
            |state, _| crate::sidebar_actions::add_project(state),
        ))
        .children(state.projects.iter().map(|p| entry(&p.name, "追加済み", t)))
}
fn iso8601_now() -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    let millis = now.subsec_millis();
    let seconds = now.as_secs();
    let days = seconds / 86_400;
    let time = seconds % 86_400;
    // Civil date from days since the epoch (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{millis:03}Z",
        time / 3_600,
        time % 3_600 / 60,
        time % 60
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::state::ConnectionStatus;
    use Onboarding::*;
    use rune::{Env, Runtime};

    #[test]
    fn onboarding_decision_waits_for_live_connected_snapshot_and_decides_once() {
        let mut state = State::default();
        state.projects.clear();
        state.projects_loaded = true;
        assert_eq!(state.onboarding_decision(), Pending);
        state.live_mode = true;
        state.connection = ConnectionStatus::Connecting {
            endpoint: String::new(),
        };
        assert_eq!(state.onboarding_decision(), Pending);
        state.connection = ConnectionStatus::Connected {
            endpoint: String::new(),
        };
        state.projects_loaded = false;
        assert_eq!(state.onboarding_decision(), Pending);
        state.projects_loaded = true;
        assert_eq!(state.onboarding_decision(), Appearance);
        state.projects = State::default().projects;
        state.onboarding = state.onboarding_decision();
        assert_eq!(state.onboarding, Hidden);
        state.projects.clear();
        assert_eq!(state.onboarding_decision(), Hidden);
        state.onboarding = Providers;
        assert_eq!(state.onboarding_decision(), Providers);
    }

    #[test]
    fn onboarding_completion_and_corrupt_storage_suppress_launch() {
        let mut state = State::default();
        state.live_mode = true;
        state.projects.clear();
        state.projects_loaded = true;
        assert_eq!(state.onboarding_decision(), Appearance);
        complete(&mut state);
        assert_eq!(state.onboarding, Hidden);
        let record = state.prefs.get(ONBOARDING_KEY).unwrap();
        let date = record["completedAt"].as_str().unwrap();
        assert_eq!(date.len(), 24);
        assert!(date.ends_with('Z'));
        assert_eq!(date.as_bytes()[10], b'T');
        state.onboarding = Pending;
        assert_eq!(state.onboarding_decision(), Hidden);
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("storage.json");
        assert!(crate::live::onboarding_store_readable(&path));
        std::fs::write(&path, "{").unwrap();
        assert!(!crate::live::onboarding_store_readable(&path));
    }

    #[test]
    fn settings_onboarding_reopen_advance_skip_and_finish() {
        let mut rt = Runtime::new(
            State::default(),
            crate::view,
            (1280.0, 800.0),
            Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.click("sidebar-settings");
        rt.click("settings-setup-show");
        assert!(rt.find("onboarding-theme").is_some());
        rt.click("onboarding-theme-light");
        assert_eq!(
            rt.state.theme_preference,
            crate::state::ThemePreference::Light
        );
        rt.click("onboarding-next");
        assert!(rt.find("onboarding-providers").is_some());
        assert!(rt.state.host_providers.is_some());
        rt.click("onboarding-skip");
        assert!(rt.find("onboarding-providers").is_none());
        assert!(rt.state.prefs.get(ONBOARDING_KEY).is_some());
        rt.click("settings-setup-show");
        assert!(rt.find("onboarding-theme").is_some());
        rt.click("onboarding-next");
        rt.click("onboarding-next");
        assert!(rt.find("onboarding-add").is_some());
        rt.click("onboarding-back");
        assert_eq!(rt.state.onboarding, Providers);
        rt.click("onboarding-next");
        rt.click("onboarding-next");
        assert_eq!(rt.state.onboarding, Hidden);
        rt.click("settings-setup-show");
        rt.click("onboarding-close");
        assert_eq!(rt.state.onboarding, Hidden);
    }
}
