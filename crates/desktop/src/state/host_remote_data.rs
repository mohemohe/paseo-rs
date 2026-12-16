use super::{
    BridgeCommand, PluginInstallation, SettingsSection, State, UsageReportView, send_host_command,
};

#[derive(Clone, Debug, PartialEq)]
pub struct RemoteProject {
    pub id: String,
    pub name: String,
    pub root_path: String,
    pub workspace_count: Option<usize>,
}

// None means that the selected host's snapshot has not arrived yet.
type Part<T> = Option<Result<T, String>>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct HostRemoteData {
    pub projects: Part<Vec<RemoteProject>>,
    pub usage: Part<Vec<UsageReportView>>,
    pub plugins: Part<Vec<PluginInstallation>>,
    pub workspaces: Part<usize>,
    pub agents: Part<usize>,
}

impl HostRemoteData {
    pub(crate) fn failed(message: String) -> Self {
        Self {
            projects: Some(Err(message.clone())),
            usage: Some(Err(message.clone())),
            plugins: Some(Err(message.clone())),
            workspaces: Some(Err(message.clone())),
            agents: Some(Err(message)),
        }
    }
}

impl State {
    pub(crate) fn fetch_host_remote_data(&mut self) {
        let Some(server_id) = self.managed_host.clone() else {
            return;
        };
        if !matches!(
            self.settings_section,
            SettingsSection::Projects
                | SettingsSection::Usage
                | SettingsSection::Plugins
                | SettingsSection::Daemon
        ) {
            return;
        }
        self.remote_settings.data = if self.settings_online()
            && send_host_command(self, BridgeCommand::FetchHostRemoteData { server_id })
        {
            HostRemoteData::default()
        } else {
            HostRemoteData::failed(
                crate::i18n::tr(self.settings.lang(), "ホストが利用できません").into(),
            )
        };
    }
}

// The editor uses this key to block saving until reload and translates it at render time.
pub(crate) const STALE_PROJECT_CONFIG: &str = "ディスク上の設定が変更されました";
pub(crate) const UNEXPECTED: &str = "ホストから予期しない応答がありました";
pub(crate) const TIMEOUT: &str = "使用状況の取得がタイムアウトしました";

impl HostRemoteData {
    pub(crate) fn localized(mut self, lang: crate::i18n::Lang) -> Self {
        use crate::i18n::tr;
        fn error<T>(part: &mut Part<T>) -> Option<&mut String> {
            part.as_mut()?.as_mut().err()
        }
        for message in [
            error(&mut self.projects),
            error(&mut self.plugins),
            error(&mut self.usage),
            error(&mut self.agents),
            error(&mut self.workspaces),
        ]
        .into_iter()
        .flatten()
        {
            *message = match message.as_str() {
                UNEXPECTED => tr(lang, UNEXPECTED),
                TIMEOUT => tr(lang, TIMEOUT),
                "デーモンに接続されていません" => {
                    tr(lang, "デーモンに接続されていません")
                }
                _ => continue,
            }
            .into();
        }
        self
    }
}
