use super::*;

pub(super) enum Operation {
    Install(String),
    Remove(String),
}

pub(super) async fn run(
    connector: &ComposerConnector,
    server_id: String,
    operation: Operation,
) -> BridgeEvent {
    let result = async {
        let mut client = host_settings::host_client(connector, &server_id).await?;
        match operation {
            Operation::Install(source) => {
                let config = client
                    .get_daemon_config()
                    .await
                    .map_err(|e| plugin_error_message(&connector.lang, e))?;
                if !config.plugins_enabled.unwrap_or(false)
                    && !set_plugins_enabled(&connector.lang, &mut client, true).await?
                {
                    return Err(tr(connector.lang.get(), "プラグインが無効になっています").into());
                }
                install_plugin(
                    &connector.lang,
                    &mut client,
                    PluginInstallSource::Registry(source),
                )
                .await?;
            }
            Operation::Remove(id) => {
                remove_plugin(&connector.lang, &mut client, id).await?;
            }
        }
        Ok(())
    }
    .await;
    BridgeEvent::HostPluginOperation { server_id, result }
}

pub(super) async fn preview(connector: &ComposerConnector, server_id: String) -> BridgeEvent {
    let result = async {
        let mut client = host_client(connector, &server_id).await?;
        match client.preview_plugin_updates().await {
            Err(paseo_client::ClientError::Rpc { code, message, .. })
                if matches!(
                    code.as_deref(),
                    Some(
                        "unknown_schema"
                            | "unknown_request"
                            | "unsupported_request"
                            | "unsupported"
                    )
                ) || (code.is_none() && {
                    let message = message.to_ascii_lowercase();
                    message.starts_with("unknown request")
                        || message.starts_with("unsupported request")
                }) =>
            {
                Ok(Vec::new())
            }
            result => result.map_err(|e| plugin_error_message(&connector.lang, e)),
        }
    }
    .await;
    BridgeEvent::HostPluginUpdatePreview { server_id, result }
}

pub(super) async fn apply(
    connector: &ComposerConnector,
    server_id: String,
    proposals: Vec<serde_json::Value>,
) -> BridgeEvent {
    let result = async {
        host_client(connector, &server_id)
            .await?
            .apply_plugin_updates(proposals)
            .await
            .map_err(|e| plugin_error_message(&connector.lang, e))
    }
    .await;
    BridgeEvent::HostPluginUpdateApplied { server_id, result }
}
