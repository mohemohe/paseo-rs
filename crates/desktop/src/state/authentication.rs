//! The account a provider signs in with, as its settings show it (upstream
//! `authentication/internal/model.ts`).
use super::*;
use paseo_protocol::{
    AuthAttempt, AuthAttemptState, AuthCancelOutcome, AuthConnectedVia, AuthSource, AuthStatus,
    AuthenticationLink,
};

const ATTEMPT_KEY: &str = "@paseo:authentication-attempt";

#[derive(Clone, PartialEq)]
#[doc(hidden)]
pub enum AuthCommand {
    /// Follows the accounts of a host, and a sign-in that was started earlier.
    Open {
        view: u64,
        server_id: String,
        attempt: Option<String>,
    },
    Ask(AuthAsk),
    Close,
}

#[derive(Clone, PartialEq)]
#[doc(hidden)]
pub enum AuthAsk {
    Observe(String),
    Start {
        source_id: String,
        method_id: String,
    },
    Input {
        attempt_id: String,
        prompt_id: String,
        value: String,
    },
    Cancel(String),
    Disconnect(String),
    Revoke(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[doc(hidden)]
pub enum AuthFailure {
    /// The host still saves an earlier sign-in.
    Finishing,
    /// The access is revoked, but the host kept the login.
    LoginLeft,
    Unknown,
}

#[derive(Clone, Debug, PartialEq)]
#[doc(hidden)]
pub enum AuthReply {
    Started(Result<Box<AuthAttempt>, AuthFailure>),
    /// The answer to the prompt with this id.
    Answered(String, Result<Box<AuthAttempt>, AuthFailure>),
    Cancelled(Result<(AuthCancelOutcome, Box<AuthAttempt>), AuthFailure>),
    Disconnected(Result<(), AuthFailure>),
    Revoked(Result<(), AuthFailure>),
}

#[derive(Clone, Debug, PartialEq)]
#[doc(hidden)]
pub enum AuthEvent {
    Online(bool),
    /// `None` when the host could not say.
    Sources(Option<Vec<AuthSource>>),
    Attempt(Box<AuthAttempt>),
    /// The host does not know this sign-in any more.
    AttemptLost(String),
    Reply(AuthReply),
}

/// What the host has not answered yet.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthPending {
    Start,
    Submit,
    Cancel,
    Disconnect,
    Revoke,
}

impl AuthPending {
    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Start => "サインインを開始しています...",
            Self::Submit => "回答を送信しています...",
            Self::Cancel => "サインインをキャンセルしています...",
            Self::Disconnect => "切断しています...",
            Self::Revoke => "アクセスを取り消しています...",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AuthNotice {
    Error(&'static str),
    Success(&'static str),
    Info(&'static str),
}

/// The account section of one provider.
pub(crate) struct Account {
    view: u64,
    server_id: String,
    pub link: AuthenticationLink,
    pub online: bool,
    pub source: Option<AuthSource>,
    pub sources_loaded: bool,
    pub attempt: Option<AuthAttempt>,
    attempt_id: Option<String>,
    pub recovering: bool,
    pub method_id: Option<String>,
    pub choosing: bool,
    pub pending: Option<AuthPending>,
    pub notice: Option<AuthNotice>,
    /// The prompt that was answered. It is never answered twice.
    pub submitted_prompt: Option<String>,
    pub answer: TextEdit,
    /// `Disconnect` or `Revoke`, while the person is asked about it.
    pub confirm: Option<AuthPending>,
}

pub(crate) fn active_attempt(attempt: Option<&AuthAttempt>) -> bool {
    attempt.is_some_and(|attempt| {
        matches!(
            attempt.state,
            AuthAttemptState::Starting | AuthAttemptState::Waiting | AuthAttemptState::Finishing
        )
    })
}

/// Whether nothing is left to come back to. A sign-in that failed can still be saving.
fn retirable(attempt: &AuthAttempt) -> bool {
    matches!(
        attempt.state,
        AuthAttemptState::Succeeded | AuthAttemptState::Cancelled
    )
}

fn guidance(failure: AuthFailure, otherwise: &'static str) -> &'static str {
    match failure {
        AuthFailure::Finishing => {
            "ホストが前回の保存をまだ完了していません。しばらく待ってから再試行してください。現在のサインインは保持されます。"
        }
        AuthFailure::LoginLeft => {
            "アクセスは取り消されましたが、保存されたログインを消去できませんでした。「切断」を選んで完了してください。もう一度取り消さないでください。"
        }
        AuthFailure::Unknown => otherwise,
    }
}

fn prompt_id(attempt: Option<&AuthAttempt>) -> Option<&str> {
    Some(&attempt?.prompt.as_ref()?.id)
}

impl Account {
    fn new(
        view: u64,
        server_id: String,
        link: AuthenticationLink,
        saved: Option<(String, Option<String>)>,
    ) -> Self {
        let recovering = saved.is_some();
        let (attempt_id, submitted_prompt) = saved.unzip();
        Self {
            view,
            server_id,
            link,
            online: false,
            source: None,
            sources_loaded: false,
            attempt: None,
            attempt_id,
            recovering,
            method_id: None,
            choosing: false,
            pending: None,
            notice: None,
            submitted_prompt: submitted_prompt.flatten(),
            answer: TextEdit::default(),
            confirm: None,
        }
    }

    /// What a scene shows without a host.
    pub(crate) fn sample(
        server_id: &str,
        link: AuthenticationLink,
        source: AuthSource,
        attempt: AuthAttempt,
    ) -> Self {
        let mut account = Self::new(0, server_id.to_owned(), link, None);
        account.online = true;
        account.attempt_id = Some(attempt.id.clone());
        account.apply_sources(vec![source]);
        account.apply_attempt(attempt);
        account
    }

    pub(crate) fn set_by_environment(&self) -> bool {
        let status = self.source.as_ref().map(|source| &source.status);
        matches!(
            status,
            Some(AuthStatus::Connected {
                via: Some(AuthConnectedVia::EnvOverride),
                ..
            })
        )
    }

    pub(crate) fn idle(&self) -> bool {
        self.online && self.pending.is_none() && !self.recovering
    }

    pub(crate) fn cancels(&self) -> bool {
        self.online
            && self.attempt_id.is_some()
            && matches!(self.pending, None | Some(AuthPending::Submit))
    }

    /// The prompt that waits for an answer.
    fn asked(&self) -> Option<&str> {
        let attempt = self.attempt.as_ref()?;
        let prompt = prompt_id(Some(attempt))?;
        let waiting = attempt.state == AuthAttemptState::Waiting;
        (waiting && self.submitted_prompt.as_deref() != Some(prompt)).then_some(prompt)
    }

    fn apply_sources(&mut self, sources: Vec<AuthSource>) {
        let AuthenticationLink {
            source_id,
            credential_type,
        } = &self.link;
        self.source = sources.into_iter().find(|source| {
            let source = &source.metadata;
            source.id == *source_id
                && (credential_type.is_none() || source.credential_type == *credential_type)
        });
        self.sources_loaded = true;
        let started = self.attempt.as_ref().map(|attempt| &attempt.method_id);
        let chosen = self.method_id.as_ref().or(started);
        let methods = self.source.iter().flat_map(|own| &own.metadata.methods);
        let ids: Vec<_> = methods.map(|method| &method.id).collect();
        self.method_id = match ids.as_slice() {
            [only] => Some((*only).clone()),
            _ => chosen.filter(|id| ids.contains(id)).cloned(),
        };
    }

    fn apply_attempt(&mut self, attempt: AuthAttempt) {
        let next = prompt_id(Some(&attempt));
        let changed = prompt_id(self.attempt.as_ref()) != next;
        if changed {
            let secret = attempt.prompt.as_ref().is_some_and(|prompt| prompt.secret);
            let answer = TextEdit::default();
            self.answer = if secret { answer.secure() } else { answer };
        }
        if changed || !active_attempt(Some(&attempt)) {
            self.pending
                .take_if(|pending| *pending == AuthPending::Submit);
        }
        let methods = self.source.iter().flat_map(|own| &own.metadata.methods);
        let known = methods
            .map(|method| &method.id)
            .any(|id| *id == attempt.method_id);
        if self.method_id.is_none() && known {
            self.method_id = Some(attempt.method_id.clone());
        }
        self.recovering = false;
        self.attempt = Some(attempt);
    }
}

impl State {
    fn attempt_key(server_id: &str, source_id: &str) -> String {
        format!(
            "{ATTEMPT_KEY}:{}",
            serde_json::json!([server_id, source_id])
        )
    }

    fn saved_attempt(&self, key: &str) -> Option<(String, Option<String>)> {
        let saved = self.prefs.get(key)?;
        let prompt = saved["submittedPrompt"].as_str().map(str::to_owned);
        Some((saved["id"].as_str()?.to_owned(), prompt))
    }

    /// Remembers which sign-in to come back to, and nothing that was asked or answered in it.
    fn save_attempt(&mut self, key: &str, id: &str, submitted: Option<&str>) {
        let saved = self.saved_attempt(key).filter(|(saved, _)| saved == id);
        let submitted = submitted.map(str::to_owned);
        let submitted = submitted.or_else(|| saved.and_then(|(_, prompt)| prompt));
        let receipt = serde_json::json!({"id": id, "submittedPrompt": submitted});
        self.prefs.set(key, receipt);
    }

    fn forget_attempt(&mut self, key: &str, id: &str) {
        if self
            .saved_attempt(key)
            .is_some_and(|(saved, _)| saved == id)
        {
            self.prefs.remove(key);
        }
    }

    /// The account of the provider that settings shows, while its host can be asked.
    fn wanted_account(&self) -> Option<(&str, &AuthenticationLink)> {
        let shown = self.page == Page::Settings
            && self.settings_section == SettingsSection::Providers
            && !self.provider_settings.adding
            && self.settings_online()
            && self.settings_supports("pluginAuthentication");
        let selected = self.provider_settings.selected.as_ref()?;
        let providers = self.host_providers.as_ref()?.as_ref().ok()?;
        let provider = providers.iter().find(|entry| entry.id == *selected)?;
        let link = provider.authentication.as_ref()?;
        shown.then_some((self.settings_target_server_id()?, link))
    }

    pub(crate) fn tick_authentication(&mut self) {
        let wanted = self.wanted_account();
        let open = self.account.as_ref();
        if wanted == open.map(|account| (account.server_id.as_str(), &account.link)) {
            return;
        }
        let Some((server_id, link)) = wanted else {
            self.account = None;
            send_host_command(self, BridgeCommand::Authentication(AuthCommand::Close));
            return;
        };
        let (server_id, link) = (server_id.to_owned(), link.clone());
        let saved = self.saved_attempt(&Self::attempt_key(&server_id, &link.source_id));
        let command = AuthCommand::Open {
            view: self.account_views + 1,
            server_id: server_id.clone(),
            attempt: saved.as_ref().map(|(id, _)| id.clone()),
        };
        if send_host_command(self, BridgeCommand::Authentication(command)) {
            self.account_views += 1;
            self.account = Some(Account::new(self.account_views, server_id, link, saved));
        }
    }

    fn ask_account(&self, ask: AuthAsk) {
        send_host_command(self, BridgeCommand::Authentication(AuthCommand::Ask(ask)));
    }

    pub(crate) fn apply_authentication(&mut self, view: u64, server_id: String, event: AuthEvent) {
        let Some(account) = self.account.as_mut().filter(|own| own.view == view) else {
            // A sign-in that started after its section closed is there to come back to.
            if let AuthEvent::Reply(AuthReply::Started(Ok(attempt))) = event
                && !retirable(&attempt)
            {
                let key = Self::attempt_key(&server_id, &attempt.source_id);
                self.save_attempt(&key, &attempt.id, None);
            }
            return;
        };
        match event {
            AuthEvent::Online(online) => account.online = online,
            AuthEvent::Sources(None) => {
                account.notice = Some(AuthNotice::Error(
                    "アカウントを確認できません。プロバイダー設定を開き直して再試行してください。",
                ));
            }
            AuthEvent::Sources(Some(sources)) => {
                let status = |own: &Account| own.source.as_ref().map(|own| own.status.clone());
                let before = account.sources_loaded.then(|| status(account));
                account.apply_sources(sources);
                let changed = before.is_some_and(|before| before != status(account));
                // The shown host reports its providers by itself.
                if changed && self.managed_host.is_some() {
                    fetch_host_providers(self, server_id);
                }
            }
            AuthEvent::Attempt(attempt) => self.show_attempt(*attempt),
            AuthEvent::AttemptLost(id) => {
                if account.attempt_id.as_ref() == Some(&id) {
                    account.attempt = None;
                    account.recovering = false;
                    account.notice = Some(AuthNotice::Error(
                        "このサインインを復元できません。ホストが再起動したか、結果の有効期限が切れた可能性があります。もう一度始める前にアカウントの状態を確認してください。",
                    ));
                }
            }
            AuthEvent::Reply(reply) => self.apply_auth_reply(reply),
        }
    }

    fn show_attempt(&mut self, attempt: AuthAttempt) {
        let Some(account) = &mut self.account else {
            return;
        };
        if account.attempt_id.as_ref() != Some(&attempt.id)
            || attempt.source_id != account.link.source_id
        {
            return;
        }
        let key = Self::attempt_key(&account.server_id, &attempt.source_id);
        let ended = retirable(&attempt).then(|| attempt.id.clone());
        account.apply_attempt(attempt);
        if let Some(id) = ended {
            self.forget_attempt(&key, &id);
        }
    }

    fn apply_auth_reply(&mut self, reply: AuthReply) {
        let Some(account) = &mut self.account else {
            return;
        };
        let answers = match &reply {
            AuthReply::Started(_) => AuthPending::Start,
            AuthReply::Answered(..) => AuthPending::Submit,
            AuthReply::Cancelled(_) => AuthPending::Cancel,
            AuthReply::Disconnected(_) => AuthPending::Disconnect,
            AuthReply::Revoked(_) => AuthPending::Revoke,
        };
        if account.pending != Some(answers) {
            return;
        }
        account.pending = None;
        match reply {
            AuthReply::Started(Ok(attempt)) => {
                let key = Self::attempt_key(&account.server_id, &attempt.source_id);
                if account.attempt_id.as_ref() != Some(&attempt.id) {
                    account.submitted_prompt = None;
                }
                account.attempt = None;
                account.attempt_id = Some(attempt.id.clone());
                if !retirable(&attempt) {
                    self.save_attempt(&key, &attempt.id, None);
                }
                self.ask_account(AuthAsk::Observe(attempt.id.clone()));
                self.show_attempt(*attempt);
            }
            AuthReply::Started(Err(failure)) => {
                account.notice = Some(AuthNotice::Error(guidance(
                    failure,
                    "サインインの開始を確認できませんでした。アカウントの状態を確認してください。再試行すると、ホストで実行中のサインインがあればそれを使用します。",
                )));
            }
            // The updates tell what the answer led to.
            AuthReply::Answered(_, Ok(_)) => {}
            AuthReply::Answered(prompt, Err(_)) => {
                if prompt_id(account.attempt.as_ref()) == Some(&prompt) {
                    account.notice = Some(AuthNotice::Error(
                        "回答が届いたか確認できませんでした。再送信はされません。サインインの状態を確認するか、いったんキャンセルしてからサインインし直してください。",
                    ));
                }
            }
            AuthReply::Cancelled(Ok((outcome, attempt))) => {
                account.notice = Some(AuthNotice::Info(match outcome {
                    AuthCancelOutcome::TooLate => {
                        "キャンセルは間に合いませんでした。ホストが保存を続けています。アカウントの状態を確認し、変更は後でやり直してください。"
                    }
                    AuthCancelOutcome::Cancelled => "サインインをキャンセルしました",
                    AuthCancelOutcome::Terminal => "サインインはすでに終了しています",
                }));
                self.show_attempt(*attempt);
            }
            AuthReply::Cancelled(Err(_)) => {
                account.notice = Some(AuthNotice::Error(
                    "キャンセルの結果がわかりません。サインインの状態を確認してください。この画面を閉じてもサインインはキャンセルされません。",
                ));
            }
            AuthReply::Disconnected(result) => {
                account.notice = Some(match result {
                    Ok(()) => AuthNotice::Success(
                        "切断しました。実行中のセッションは、発行済みの認証情報を保持している場合があります。",
                    ),
                    Err(failure) => AuthNotice::Error(guidance(
                        failure,
                        "切断できませんでした。ホストの接続を確認して、もう一度お試しください。",
                    )),
                });
            }
            AuthReply::Revoked(result) => {
                account.notice = Some(match result {
                    Ok(()) => AuthNotice::Success("アクセスを取り消して切断しました"),
                    Err(failure) => AuthNotice::Error(guidance(
                        failure,
                        "アクセスを取り消せませんでした。ホストの接続を確認して、もう一度お試しください。",
                    )),
                });
            }
        }
    }

    pub(crate) fn start_sign_in(&mut self) {
        let Some(account) = &mut self.account else {
            return;
        };
        if !account.idle()
            || account.source.is_none()
            || account.set_by_environment()
            || active_attempt(account.attempt.as_ref())
        {
            return;
        }
        let Some(method_id) = account.method_id.clone() else {
            return;
        };
        account.pending = Some(AuthPending::Start);
        account.notice = None;
        let source_id = account.link.source_id.clone();
        self.ask_account(AuthAsk::Start {
            source_id,
            method_id,
        });
    }

    pub(crate) fn submit_auth_answer(&mut self) {
        let Some(account) = &mut self.account else {
            return;
        };
        let (Some(attempt_id), Some(prompt_id)) = (
            account.attempt_id.clone(),
            account.asked().map(str::to_owned),
        ) else {
            return;
        };
        if !account.idle() || account.answer.text.is_empty() {
            return;
        }
        let value = account.answer.text.clone();
        account.answer = TextEdit::default();
        account.pending = Some(AuthPending::Submit);
        account.submitted_prompt = Some(prompt_id.clone());
        account.notice = None;
        let key = Self::attempt_key(&account.server_id, &account.link.source_id);
        self.save_attempt(&key, &attempt_id, Some(&prompt_id));
        self.ask_account(AuthAsk::Input {
            attempt_id,
            prompt_id,
            value,
        });
    }

    pub(crate) fn cancel_sign_in(&mut self) {
        let Some(account) = self.account.as_mut().filter(|own| own.cancels()) else {
            return;
        };
        let Some(id) = account.attempt_id.clone() else {
            return;
        };
        account.pending = Some(AuthPending::Cancel);
        account.notice = None;
        self.ask_account(AuthAsk::Cancel(id));
    }

    /// Reads the sign-in again.
    pub(crate) fn check_sign_in(&mut self) {
        let Some(account) = self.account.as_mut().filter(|own| own.idle()) else {
            return;
        };
        let Some(id) = account.attempt_id.clone() else {
            return;
        };
        account.attempt = None;
        account.recovering = true;
        self.ask_account(AuthAsk::Observe(id));
    }

    /// Does what the person confirmed.
    pub(crate) fn end_account(&mut self) {
        let Some(account) = &mut self.account else {
            return;
        };
        let Some(change) = account.confirm.take() else {
            return;
        };
        if !account.idle() || account.set_by_environment() {
            return;
        }
        account.pending = Some(change);
        account.notice = None;
        let source_id = account.link.source_id.clone();
        self.ask_account(match change {
            AuthPending::Revoke => AuthAsk::Revoke(source_id),
            _ => AuthAsk::Disconnect(source_id),
        });
    }

    pub(crate) fn open_auth_link(&mut self, url: &str) {
        let lang = self.settings.lang();
        let opened = if self.live_mode {
            crate::editors::open_browser_url(lang, url).is_ok()
        } else {
            let url = url.to_owned();
            self.outgoing_actions
                .push(MockOutgoingAction::ExternalUrlRequested { url });
            true
        };
        if let Some(account) = &mut self.account {
            account.notice = Some(if opened {
                AuthNotice::Success(
                    "ブラウザーで開きました。ここに戻るとサインインの進行状況を確認できます。",
                )
            } else {
                AuthNotice::Error(
                    "リンクを開けませんでした。表示されている URL をブラウザーにコピーするか、リンクを開く操作がブロックされていないか確認して再試行してください。",
                )
            });
        }
    }
}

#[cfg(test)]
#[path = "authentication_tests.rs"]
mod tests;
