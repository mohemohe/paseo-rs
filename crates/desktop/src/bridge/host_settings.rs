//! Settings use short-lived sessions. The workspace and registry stay on the manager.
use super::*;
use crate::state::ServerInfoView;
use paseo_client::ClientError;
use paseo_protocol::DaemonGetStatusResponsePayload;

pub(super) fn server_info_view(client: &DaemonClient) -> ServerInfoView {
    let info = client.server_info();
    ServerInfoView {
        server_id: info.server_id.as_str().to_owned(),
        hostname: info.hostname.clone(),
        desktop_managed: info.desktop_managed.unwrap_or(false),
        version: info.version.clone(),
        features: info
            .features
            .iter()
            .flatten()
            .filter(|(_, value)| value.as_bool() == Some(true))
            .map(|(name, _)| name.clone())
            .collect(),
    }
}

pub(super) async fn manager_client(
    connector: &ComposerConnector,
    server_id: &str,
) -> Result<DaemonClient, String> {
    if server_id != connector.manager_id {
        return Err(tr(connector.lang.get(), "接続先のホストが変更されました").into());
    }
    let client = connector.connect().await.map_err(|e| e.to_string())?;
    if client.server_info().server_id.as_str() != server_id {
        return Err(tr(connector.lang.get(), "接続先のホストが変更されました").into());
    }
    Ok(client)
}

pub(super) async fn host_client(
    connector: &ComposerConnector,
    server_id: &str,
) -> Result<DaemonClient, String> {
    if server_id == connector.manager_id {
        return manager_client(connector, server_id).await;
    }
    // Route admission checks the live registration, including during restart retries.
    DaemonClient::connect_routed(
        &connector.endpoint,
        &connector.home,
        connector.timeout,
        &connector.identity.snapshot(),
        server_id,
    )
    .await
    .map_err(|e| connected_host_error(connector.lang.get(), e))
}

pub(super) async fn remote_settings(
    connector: &ComposerConnector,
    server_id: String,
    enabled: Option<bool>,
) -> BridgeEvent {
    let mut info = None;
    let config = async {
        let mut client = host_client(connector, &server_id).await?;
        info = Some(server_info_view(&client));
        let config = match enabled {
            Some(enabled) => client
                .set_daemon_config(paseo_protocol::MutableDaemonConfigPatch {
                    plugins_enabled: Some(enabled),
                    ..Default::default()
                })
                .await
                .map_err(|e| plugin_error_message(&connector.lang, e))?,
            None => client
                .get_daemon_config()
                .await
                .map_err(|e| connected_host_error(connector.lang.get(), e))?,
        };
        serde_json::to_value(config).map_err(|e| e.to_string())
    }
    .await;
    BridgeEvent::RemoteSettings {
        server_id,
        info,
        config,
    }
}

pub(super) async fn status(
    lang: &LangHandle,
    client: &mut DaemonClient,
) -> Result<DaemonGetStatusResponsePayload, String> {
    let status = client
        .daemon_status(false)
        .await
        .map_err(|e| connected_host_error(lang.get(), e))?;
    if status.server_id != client.server_info().server_id.as_str() {
        return Err(tr(lang.get(), "デーモンの状態を確認できませんでした").into());
    }
    Ok(status)
}

#[derive(Clone, Copy)]
pub(crate) struct WorkerInstance<'a> {
    pid: u32,
    started_at: Option<&'a str>,
}

impl<'a> WorkerInstance<'a> {
    fn from_status(status: &'a DaemonGetStatusResponsePayload) -> Self {
        Self {
            pid: status.pid,
            started_at: status.started_at.as_value().map(String::as_str),
        }
    }
}

pub(crate) enum RestartEvidence<'a> {
    ManagerHandshake {
        acknowledged: bool,
    },
    Routed {
        previous: WorkerInstance<'a>,
        current: WorkerInstance<'a>,
    },
}

pub(crate) fn restart_complete(
    expected: &str,
    actual: &str,
    evidence: RestartEvidence<'_>,
) -> Result<bool, &'static str> {
    if expected != actual {
        return Err("再接続先のホストが異なります。");
    }
    Ok(match evidence {
        RestartEvidence::ManagerHandshake { acknowledged } => acknowledged,
        RestartEvidence::Routed { previous, current } => {
            // The Rust CLI can recreate the daemon in the same process.
            previous.pid != current.pid
                || matches!((previous.started_at, current.started_at), (Some(a), Some(b)) if a != b)
        }
    })
}

// A manager handshake says nothing about a routed worker. Each attempt opens a new
// route so it can follow the registration when the manager reconnects to the worker.
async fn wait_for_replacement(
    connector: &ComposerConnector,
    server_id: &str,
    previous: WorkerInstance<'_>,
    expected_version: Option<&str>,
) -> Result<(), String> {
    time::timeout(Duration::from_secs(600), async {
        loop {
            time::sleep(Duration::from_millis(250)).await;
            if let Ok(mut client) = host_client(connector, server_id).await
                && let Ok(worker) = status(&connector.lang, &mut client).await
                && restart_complete(
                    server_id,
                    &worker.server_id,
                    RestartEvidence::Routed {
                        previous,
                        current: WorkerInstance::from_status(&worker),
                    },
                )
                .map_err(|key| tr(connector.lang.get(), key))?
            {
                if let Some(expected) = expected_version {
                    let actual = worker.version.as_value().map(String::as_str);
                    if actual != Some(expected) {
                        let lang = connector.lang.get();
                        return Err(trf(
                            lang,
                            "更新後のバージョンが一致しません。期待値: {0}、実際: {1}",
                            &[expected, actual.unwrap_or_else(|| tr(lang, "不明"))],
                        ));
                    }
                }
                return Ok(());
            }
        }
    })
    .await
    .map_err(|_| tr(connector.lang.get(), "ホストの再起動を確認できませんでした").to_owned())?
}

pub(super) async fn restart_host(
    connector: &ComposerConnector,
    server_id: &str,
    kill_terminals: bool,
) -> Result<(), String> {
    let mut client = host_client(connector, server_id).await?;
    let remote = server_id != connector.manager_id;
    let previous = if remote {
        Some(status(&connector.lang, &mut client).await?)
    } else {
        None
    };
    match client
        .restart_server_with(
            Some(format!("settings_daemon_restart_{server_id}")),
            kill_terminals.then_some(true),
        )
        .await
    {
        Ok(_) => {}
        Err(ClientError::Closed { .. } | ClientError::Timeout { .. }) if remote => {}
        Err(error) => return Err(connected_host_error(connector.lang.get(), error)),
    }
    drop(client);
    if let Some(previous) = previous {
        wait_for_replacement(
            connector,
            server_id,
            WorkerInstance::from_status(&previous),
            None,
        )
        .await?;
    }
    Ok(())
}

pub(super) async fn update_host(
    connector: &ComposerConnector,
    server_id: &str,
    progress: impl FnMut(paseo_protocol::DaemonUpdatePhase) + Send,
) -> Result<String, String> {
    let mut client = host_client(connector, server_id).await?;
    if !client.supports_daemon_self_update()
        || (server_id != connector.manager_id && client.server_info().desktop_managed == Some(true))
    {
        return Err(tr(connector.lang.get(), "このデーモンは更新に対応していません").into());
    }
    let previous = if server_id != connector.manager_id {
        Some(status(&connector.lang, &mut client).await?)
    } else {
        None
    };
    let result = client
        .daemon_update_with_progress(progress)
        .await
        .map_err(|e| connected_host_error(connector.lang.get(), e))?;
    drop(client);
    if !result.success {
        return Err(result
            .error
            .0
            .unwrap_or_else(|| tr(connector.lang.get(), "デーモンを更新できませんでした").into()));
    }
    let version = result.new_version.0.unwrap_or_default();
    if let Some(previous) = previous {
        if version.is_empty() {
            return Err(tr(
                connector.lang.get(),
                "更新後のバージョンを確認できませんでした",
            )
            .into());
        }
        wait_for_replacement(
            connector,
            server_id,
            WorkerInstance::from_status(&previous),
            Some(&version),
        )
        .await?;
    }
    Ok(version)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn routed_restart_requires_a_new_instance_of_the_selected_host() {
        let before = "2026-12-16T01:00:00Z";
        let after = "2026-12-16T01:01:00Z";
        let check = |id: &str, pid, started_at: Option<&str>| {
            restart_complete(
                "host",
                id,
                RestartEvidence::Routed {
                    previous: WorkerInstance {
                        pid: 42,
                        started_at: Some(before),
                    },
                    current: WorkerInstance { pid, started_at },
                },
            )
        };
        assert!(check("host", 42, Some(after)).unwrap());
        assert!(!check("host", 42, Some(before)).unwrap());
        assert!(check("host", 43, Some(before)).unwrap());
        assert!(!check("host", 42, None).unwrap());
        assert!(check("other", 43, Some(after)).is_err());
    }
}
