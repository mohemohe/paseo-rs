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
        return Err("接続先のホストが変更されました".into());
    }
    let client = connector.connect().await.map_err(|e| e.to_string())?;
    if client.server_info().server_id.as_str() != server_id {
        return Err("接続先のホストが変更されました".into());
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
        &desktop_identity(),
        server_id,
    )
    .await
    .map_err(connected_host_error)
}

pub(super) async fn remote_settings(
    connector: &ComposerConnector,
    server_id: String,
    enabled: Option<bool>,
) -> BridgeEvent {
    let mut info = None;
    let plugins_enabled = async {
        let mut client = host_client(connector, &server_id).await?;
        info = Some(server_info_view(&client));
        match enabled {
            Some(enabled) => set_plugins_enabled(&mut client, enabled).await,
            None => client
                .get_daemon_config()
                .await
                .map(|config| config.plugins_enabled.unwrap_or(false))
                .map_err(connected_host_error),
        }
    }
    .await;
    BridgeEvent::RemoteSettings {
        server_id,
        info,
        plugins_enabled,
    }
}

async fn status(client: &mut DaemonClient) -> Result<Box<DaemonGetStatusResponsePayload>, String> {
    let id = new_request_id();
    let request = paseo_client::daemon_status_request(&id, false);
    match client
        .request(request, &id)
        .await
        .map_err(connected_host_error)?
    {
        SessionOutboundMessage::DaemonGetStatusResponse { payload }
            if payload.server_id == client.server_info().server_id.as_str() =>
        {
            Ok(payload)
        }
        _ => Err("デーモンの状態を確認できませんでした".into()),
    }
}

// A manager handshake says nothing about a routed worker. Each attempt opens a new
// route so it can follow the registration when the manager reconnects to the worker.
async fn wait_for_replacement(
    connector: &ComposerConnector,
    server_id: &str,
    pid: u32,
    expected_version: Option<&str>,
) -> Result<(), String> {
    time::timeout(Duration::from_secs(600), async {
        loop {
            time::sleep(Duration::from_millis(250)).await;
            if let Ok(mut client) = host_client(connector, server_id).await
                && let Ok(worker) = status(&mut client).await
                && worker.pid != pid
            {
                if let Some(expected) = expected_version {
                    let actual = worker.version.as_value().map_or("不明", String::as_str);
                    if actual != expected {
                        return Err(format!(
                            "更新後のバージョンが一致しません。期待値: {expected}、実際: {actual}"
                        ));
                    }
                }
                return Ok(());
            }
        }
    })
    .await
    .map_err(|_| "ホストの再起動を確認できませんでした".to_owned())?
}

pub(super) async fn restart_host(
    connector: &ComposerConnector,
    server_id: &str,
) -> Result<(), String> {
    let mut client = host_client(connector, server_id).await?;
    let remote = server_id != connector.manager_id;
    let pid = if remote {
        Some(status(&mut client).await?.pid)
    } else {
        None
    };
    match client
        .restart_server(Some(format!("settings_daemon_restart_{server_id}")))
        .await
    {
        Ok(_) => {}
        Err(ClientError::Closed { .. } | ClientError::Timeout { .. }) if remote => {}
        Err(error) => return Err(connected_host_error(error)),
    }
    drop(client);
    if let Some(pid) = pid {
        wait_for_replacement(connector, server_id, pid, None).await?;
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
        return Err("このデーモンは更新に対応していません".into());
    }
    let pid = if server_id != connector.manager_id {
        Some(status(&mut client).await?.pid)
    } else {
        None
    };
    let result = client
        .daemon_update_with_progress(progress)
        .await
        .map_err(connected_host_error)?;
    drop(client);
    if !result.success {
        return Err(result
            .error
            .0
            .unwrap_or_else(|| "更新に失敗しました".into()));
    }
    let version = result.new_version.0.unwrap_or_default();
    if let Some(pid) = pid {
        if version.is_empty() {
            return Err("更新後のバージョンを確認できませんでした".into());
        }
        wait_for_replacement(connector, server_id, pid, Some(&version)).await?;
    }
    Ok(version)
}
