//! The account a provider signs in with (upstream `provider-authentication.tsx`).
use super::*;
use crate::i18n::tr_en;
use crate::state::{Account, AuthNotice, AuthPending, active_attempt};
use crate::view::action_button;
use paseo_protocol::{
    AuthAction, AuthAttempt, AuthAttemptState, AuthSignInReason, AuthSource, AuthStatus,
};
use rune_kit::{Dialog, Kit, Menu, MenuItem, TextInput};

struct View<'a> {
    account: &'a Account,
    lang: Lang,
    t: &'a Theme,
    kit: &'a Kit,
}

/// Nothing for a provider that does not name an account.
pub(super) fn render(
    state: &State,
    provider: &HostProviderView,
    t: &Theme,
    kit: &Kit,
    layer: &mut Vec<El>,
) -> Option<El> {
    let link = provider.authentication.as_ref()?;
    let lang = state.settings.lang();
    let account = state.account.as_ref().filter(|own| own.link == *link);
    let view = account.map(|account| View {
        account,
        lang,
        t,
        kit,
    });
    let title = account.and_then(|own| own.source.as_ref());
    let title = title.map_or(tr(lang, "プロバイダーのアカウント"), |own| {
        &own.metadata.label
    });
    let body = if !state.settings_online() {
        vec![notice(
            AuthNotice::Info(
                "ホストがオフラインです。このアカウントを管理するには再接続してください。",
            ),
            lang,
            t,
        )]
    } else if !state.settings_supports("pluginAuthentication") {
        vec![notice(
            AuthNotice::Info(
                "このプロバイダーのアカウントを管理するには、ホストを更新してください",
            ),
            lang,
            t,
        )]
    } else if let Some(view) = &view {
        view.confirmation(layer);
        view.body(provider.status == "ready", layer)
    } else {
        vec![muted(
            "provider-account-status",
            tr(lang, "アカウントを確認中..."),
            t,
        )]
    };
    let content = col().w_full().gap(12.).children(body);
    Some(section("provider-account", title, t).mb(0.).child(content))
}

fn line(key: &str, message: &str, color: Color) -> El {
    text(message.to_owned())
        .key(key)
        .w_full()
        .wrap()
        .font(type_scale::base())
        .color(color)
}

fn muted(key: &str, message: &str, t: &Theme) -> El {
    line(key, message, t.foreground_muted)
}

fn alert(key: &str, message: &str, color: Color, t: &Theme) -> El {
    let message = message.to_owned();
    let words = text(message.clone())
        .w_full()
        .wrap()
        .selectable(true)
        .font(type_scale::sm())
        .color(color);
    col()
        .key(key)
        .role("alert")
        .label(message)
        .w_full()
        .px(12.)
        .py(8.)
        .radius(6.)
        .fill(t.surface1)
        .border(1., t.border)
        .child(words)
}

fn notice(notice: AuthNotice, lang: Lang, t: &Theme) -> El {
    let (message, color) = match notice {
        AuthNotice::Error(message) => (message, t.status_danger),
        AuthNotice::Success(message) => (message, t.status_success),
        AuthNotice::Info(message) => (message, t.foreground_muted),
    };
    alert("provider-account-notice", tr(lang, message), color, t)
}

fn buttons(key: &str) -> El {
    row().key(key).w_full().flex_wrap().gap(8.)
}

impl View<'_> {
    fn tr(&self, japanese: &'static str) -> &'static str {
        tr(self.lang, japanese)
    }

    fn button(
        &self,
        key: impl Into<String>,
        label: &str,
        enabled: bool,
        press: impl Fn(&mut State) + 'static,
    ) -> El {
        let (fill, ink) = (self.t.surface3, self.t.foreground);
        action_button(key, label, label, enabled, fill, ink, move |s, _| press(s))
    }

    fn body(&self, provider_ready: bool, layer: &mut Vec<El>) -> Vec<El> {
        let (own, lang, t) = (self.account, self.lang, self.t);
        let attempt = own.attempt.as_ref();
        let active = active_attempt(attempt);
        let environment = own.set_by_environment();
        let mut parts = self.status(provider_ready);
        let shown = own
            .notice
            .filter(|notice| !environment || matches!(notice, AuthNotice::Error(_)));
        parts.extend(shown.map(|shown| notice(shown, lang, t)));
        if let Some(pending) = own.pending {
            parts.push(
                muted("provider-account-pending", self.tr(pending.label()), t).role("status"),
            );
        }
        if own.recovering {
            let message = self.tr("サインインを復元しています...");
            parts.push(muted("provider-account-recovering", message, t));
        }
        if let Some(attempt) = attempt.filter(|_| active || !environment) {
            self.attempt(attempt, active, &mut parts);
        }
        if let Some(source) = own.source.as_ref().filter(|_| !active) {
            self.controls(source, &mut parts, layer);
        }
        parts
    }

    fn status(&self, provider_ready: bool) -> Vec<El> {
        let (own, t) = (self.account, self.t);
        let status = own.source.as_ref().map(|source| &source.status);
        let mut key = None;
        let message = match status {
            None if !own.sources_loaded => self.tr("アカウントを確認中...").to_owned(),
            None | Some(AuthStatus::Unavailable { .. }) => {
                self.tr("アカウントの認証元を利用できません").to_owned()
            }
            Some(AuthStatus::Error { .. }) => self.tr("アカウントを確認できません").to_owned(),
            Some(AuthStatus::SignInRequired { reason }) => self
                .tr(if *reason == AuthSignInReason::Missing {
                    "サインアウト済み"
                } else {
                    "もう一度サインインしてください"
                })
                .to_owned(),
            Some(AuthStatus::Connected {
                account_label,
                env_key,
                ..
            }) => {
                key = env_key.as_ref();
                let connected = match env_key {
                    _ if !own.set_by_environment() => self.tr("接続済み").to_owned(),
                    Some(key) => trf(self.lang, "{0} で接続済み", &[key]),
                    None => self.tr("環境変数で接続済み").to_owned(),
                };
                match account_label.as_deref() {
                    Some(label) if !label.is_empty() => format!("{connected} · {label}"),
                    _ => connected,
                }
            }
        };
        let badge = own.set_by_environment().then(|| {
            text(self.tr("環境変数による上書き"))
                .font(type_scale::sm_medium())
                .color(t.foreground_muted)
                .px(6.)
                .radius(4.)
                .fill(t.surface2)
        });
        let words = text(message)
            .key("provider-account-status")
            .font(type_scale::base())
            .color(t.foreground);
        let mut parts = vec![
            buttons("provider-account-line")
                .center_y()
                .child(words)
                .children(badge),
        ];
        if own.set_by_environment() {
            let hint = match key {
                Some(key) => trf(
                    self.lang,
                    "ここでサインインを管理するには、ホストの環境変数 {0} を消去してください",
                    &[key],
                ),
                None => self
                    .tr("ここでサインインを管理するには、ホストの環境変数を消去してください")
                    .to_owned(),
            };
            parts.push(muted("provider-account-environment", &hint, t));
        }
        if provider_ready && !matches!(status, Some(AuthStatus::Connected { .. })) {
            let hint = self.tr(
                "プロバイダーは現在の設定で利用できます。このアカウントへのサインインは任意です",
            );
            parts.push(muted("provider-account-optional", hint, t));
        }
        if !own.online && own.sources_loaded {
            let message =
                self.tr("ホストがオフラインです。サインインを続けるには再接続してください。");
            parts.push(alert(
                "provider-account-offline",
                message,
                t.foreground_muted,
                t,
            ));
        }
        if let Some(AuthStatus::Error { message } | AuthStatus::Unavailable { message }) = status {
            parts.push(alert("provider-account-error", message, t.status_danger, t));
        }
        parts
    }

    fn attempt(&self, attempt: &AuthAttempt, active: bool, parts: &mut Vec<El>) {
        let (own, t) = (self.account, self.t);
        let label = match attempt.state {
            AuthAttemptState::Starting => "サインインを開始しています...",
            AuthAttemptState::Waiting => "サインインしています...",
            AuthAttemptState::Finishing => "完了処理中...",
            AuthAttemptState::Succeeded => "サインインが完了しました",
            AuthAttemptState::Failed => "サインインに失敗しました",
            AuthAttemptState::Cancelled => "サインインをキャンセルしました",
            AuthAttemptState::Expired => "サインインの有効期限が切れました",
        };
        parts.push(line("provider-sign-in-state", self.tr(label), t.foreground).role("status"));
        if let Some(error) = &attempt.error {
            parts.push(alert("provider-sign-in-error", error, t.status_danger, t));
        }
        if let Some(step) = attempt.step.as_ref().filter(|_| active) {
            parts.push(line("provider-sign-in-step", &step.message, t.foreground));
            let actions = step.actions.iter().enumerate();
            parts.extend(actions.map(|(index, action)| self.action(index, action)));
        }
        if let Some(prompt) = attempt.prompt.as_ref().filter(|_| active) {
            let enabled = own.idle() && own.submitted_prompt.as_ref() != Some(&prompt.id);
            let mut input = TextInput::new(&own.answer)
                .label(prompt.label.clone())
                .width(Some(320.))
                .text_style(type_scale::base())
                .read_only(!enabled)
                .on_edit(|s: &mut State| {
                    &mut s.account.as_mut().expect("the account is shown").answer
                })
                .on_submit(|s: &mut State, _| s.submit_auth_answer());
            if prompt.secret {
                input = input.secure();
            }
            let label = text(prompt.label.clone())
                .font(type_scale::sm())
                .color(t.foreground_muted);
            let submit = self.button(
                "provider-sign-in-submit",
                self.tr("回答を送信"),
                enabled && !own.answer.text.is_empty(),
                State::submit_auth_answer,
            );
            let input = input
                .build(self.kit)
                .key("provider-sign-in-answer")
                .disabled(!enabled)
                .shrink()
                .min_w(0.);
            let line = row().w_full().gap(8.).center_y().child(input).child(submit);
            let answer = col().key("provider-sign-in-prompt").w_full().gap(8.);
            parts.push(answer.child(label).child(line));
        }
        if active || attempt.state == AuthAttemptState::Failed {
            let cancel = self.tr("サインインをキャンセル");
            let check = self.tr("サインインの状態を確認");
            parts.push(
                buttons("provider-sign-in-controls")
                    .child(self.button(
                        "provider-sign-in-cancel",
                        cancel,
                        own.cancels(),
                        State::cancel_sign_in,
                    ))
                    .child(self.button(
                        "provider-sign-in-check",
                        check,
                        own.idle(),
                        State::check_sign_in,
                    )),
            );
        }
    }

    fn copy(&self, index: usize, label: &'static str, value: &str) -> El {
        let (fill, ink) = (self.t.surface3, self.t.foreground);
        let (label, value) = (self.tr(label), value.to_owned());
        let key = format!("provider-sign-in-copy-{index}");
        let copy = move |s: &mut State, tx: &mut rune::Tx| {
            tx.copy(value.clone());
            if let Some(account) = &mut s.account {
                account.notice = Some(AuthNotice::Success("コピーしました"));
            }
        };
        action_button(key, label, label, self.account.idle(), fill, ink, copy)
    }

    fn action(&self, index: usize, action: &AuthAction) -> El {
        let t = self.t;
        let code = |value: &str| {
            text(value.to_owned())
                .key(format!("provider-sign-in-value-{index}"))
                .w_full()
                .wrap()
                .selectable(true)
                .font(type_scale::code())
                .color(t.foreground)
        };
        let hint = |words: &str| muted(&format!("provider-sign-in-hint-{index}"), words, t);
        let (above, value, controls) = match action {
            AuthAction::OpenUrl { url, label } => {
                let target = url.clone();
                let open = self.button(
                    format!("provider-sign-in-open-{index}"),
                    label,
                    self.account.idle(),
                    move |s| s.open_auth_link(&target),
                );
                let copy = self.copy(index, "リンクをコピー", url);
                (None, hint(url).selectable(true), vec![open, copy])
            }
            AuthAction::ShowCode {
                code: value,
                instruction,
            } => {
                let copy = self.copy(index, "コードをコピー", value);
                (Some(hint(instruction)), code(value), vec![copy])
            }
            AuthAction::CopyCommand { command, label } => {
                let copy = self.copy(index, "コマンドをコピー", command);
                let block = col()
                    .w_full()
                    .px(12.)
                    .py(8.)
                    .radius(6.)
                    .fill(t.surface1)
                    .border(1., t.border)
                    .child(code(command));
                (Some(hint(label)), block, vec![copy])
            }
        };
        col()
            .key(format!("provider-sign-in-action-{index}"))
            .w_full()
            .gap(8.)
            .children(above)
            .child(value)
            .child(buttons("provider-sign-in-action-controls").children(controls))
    }

    fn controls(&self, source: &AuthSource, parts: &mut Vec<El>, layer: &mut Vec<El>) {
        let own = self.account;
        if matches!(source.status, AuthStatus::Unavailable { .. }) || own.set_by_environment() {
            return;
        }
        if source.metadata.methods.len() > 1 {
            parts.push(self.methods(source, layer));
        }
        let label = match &own.attempt {
            None => "サインイン",
            Some(attempt) if attempt.state == AuthAttemptState::Succeeded => "サインインし直す",
            Some(_) => "サインインを再試行",
        };
        let ready = own.idle() && own.method_id.is_some();
        let sign_in = self.tr(label);
        let mut line = buttons("provider-account-controls").child(self.button(
            "provider-sign-in",
            sign_in,
            ready,
            State::start_sign_in,
        ));
        if matches!(source.status, AuthStatus::Connected { .. }) {
            let ask = |change| {
                move |s: &mut State| {
                    if let Some(account) = &mut s.account {
                        account.confirm = Some(change);
                    }
                }
            };
            let label = tr_en(self.lang, "切断", "Disconnect");
            let disconnect = ask(AuthPending::Disconnect);
            line = line.child(self.button("provider-disconnect", label, own.idle(), disconnect));
            if source.metadata.supports_revoke {
                let label = self.tr("取り消す");
                let revoke = ask(AuthPending::Revoke);
                line = line.child(self.button("provider-revoke", label, own.idle(), revoke));
            }
        }
        parts.push(line);
    }

    fn methods(&self, source: &AuthSource, layer: &mut Vec<El>) -> El {
        let (own, t) = (self.account, self.t);
        let enabled = own.idle();
        let label = self.tr("サインイン方法");
        let methods = &source.metadata.methods;
        let chosen = methods
            .iter()
            .find(|method| own.method_id.as_ref() == Some(&method.id));
        let shown = chosen.map_or(self.tr("方法を選択"), |method| &method.label);
        let mut trigger = row()
            .key("provider-sign-in-method")
            .role("button")
            .label(format!("{label}: {shown}"))
            .focusable(enabled)
            .disabled(!enabled)
            .center_y()
            .gap(8.)
            .px(12.)
            .py(6.)
            .radius(6.)
            .fill(t.surface2)
            .hover_fill(t.surface_hover)
            .child(
                text(shown.to_owned())
                    .font(type_scale::base())
                    .color(t.foreground)
                    .shrink()
                    .min_w(0.)
                    .truncate(),
            )
            .child(icon(&icons::CHEVRON_DOWN, 16.).color(t.foreground_muted));
        if enabled {
            trigger = trigger.on_press(|s: &mut State| {
                if let Some(account) = &mut s.account {
                    account.choosing = !account.choosing;
                }
            });
        }
        let choose = |id: Option<String>| {
            move |s: &mut State| {
                if let Some(account) = &mut s.account {
                    account.choosing = false;
                    account.method_id = id.clone().or(account.method_id.take());
                }
            }
        };
        let menu = Menu::new("provider-sign-in-methods")
            .label(label)
            .trigger(trigger)
            .open(own.choosing && enabled)
            .min_width(190.);
        let control = methods
            .iter()
            .fold(menu, |menu, method| {
                let item = MenuItem::new(method.label.clone())
                    .key(format!("provider-sign-in-method-{}", method.id))
                    .checked(own.method_id.as_ref() == Some(&method.id))
                    .on_select(choose(Some(method.id.clone())));
                menu.item(item)
            })
            .on_close(choose(None))
            .build(self.kit, layer);
        let label = text(label).font(type_scale::sm()).color(t.foreground_muted);
        let line = row().w_full().child(control);
        let group = col().key("provider-sign-in-method-field").w_full().gap(8.);
        group.child(label).child(line)
    }

    fn confirmation(&self, layer: &mut Vec<El>) {
        let t = self.t;
        let Some(change) = self.account.confirm else {
            return;
        };
        let (title, message, label) = if change == AuthPending::Revoke {
            (
                self.tr("アカウントのアクセスを取り消しますか？"),
                self.tr("リモートのアクセスを取り消し、確認後に切断します。"),
                self.tr("取り消す"),
            )
        } else {
            (
                self.tr("アカウントを切断しますか？"),
                self.tr("この認証元に保存されたログインを消去します。実行中のセッションは、発行済みの認証情報を保持している場合があります。"),
                tr_en(self.lang, "切断", "Disconnect"),
            )
        };
        let close = |s: &mut State| {
            if let Some(account) = &mut s.account {
                account.confirm = None;
            }
        };
        let cancel = self.tr("キャンセル");
        let actions = row()
            .gap(8.)
            .child(self.button("provider-account-keep", cancel, true, close))
            .child(action_button(
                "provider-account-confirm",
                label,
                label,
                true,
                t.destructive,
                Color::WHITE,
                |s, _| s.end_account(),
            ));
        let heading = text(title)
            .w_full()
            .wrap()
            .font(type_scale::xl())
            .color(t.foreground);
        let body = col()
            .w_full()
            .padding(20.)
            .gap(12.)
            .child(heading)
            .child(muted("provider-account-warning", message, t));
        Dialog::new("provider-account-dialog", title)
            .open(true)
            .width(460.)
            .fit()
            .header(false)
            .child(body)
            .footer(actions)
            .on_close(close)
            .build(self.kit, layer);
    }
}
