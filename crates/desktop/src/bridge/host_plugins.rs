use super::*;

pub(crate) fn install_source(
    lang: Lang,
    input: &str,
    supports_sources: bool,
) -> Result<PluginInstallSource, String> {
    let source = input.trim();
    if supports_sources && !source.is_empty() {
        Ok(PluginInstallSource::Registry(source.into()))
    } else if source.starts_with('/') || source == "~" || source.starts_with("~/") {
        Ok(PluginInstallSource::Directory(source.into()))
    } else {
        Err(tr(
            lang,
            "ホスト上の絶対パスまたは ~/ で始まるパスを入力してください",
        )
        .into())
    }
}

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
        let result = async {
            match operation {
                Operation::Install(source) => {
                    let source = install_source(
                        connector.lang.get(),
                        &source,
                        server_info_view(&client)
                            .features
                            .contains("pluginSourceInstallation"),
                    )?;
                    let config = client
                        .get_daemon_config()
                        .await
                        .map_err(|e| plugin_error_message(&connector.lang, e))?;
                    if !config.plugins_enabled.unwrap_or(false)
                        && !set_plugins_enabled(&connector.lang, &mut client, true).await?
                    {
                        return Err(
                            tr(connector.lang.get(), "プラグインが無効になっています").into()
                        );
                    }
                    install_plugin(&connector.lang, &mut client, source).await?;
                }
                Operation::Remove(id) => {
                    remove_plugin(&connector.lang, &mut client, id).await?;
                }
            }
            Ok(())
        }
        .await;
        client.completed();
        result
    }
    .await;
    BridgeEvent::HostPluginOperation { server_id, result }
}

pub(super) async fn preview(connector: &ComposerConnector, server_id: String) -> BridgeEvent {
    let result = async {
        let mut client = host_client(connector, &server_id).await?;
        let result = match client.preview_plugin_updates().await {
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
        };
        client.completed();
        result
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
        let mut client = host_client(connector, &server_id).await?;
        let result = client
            .apply_plugin_updates(proposals)
            .await
            .map_err(|e| plugin_error_message(&connector.lang, e));
        client.completed();
        result
    }
    .await;
    BridgeEvent::HostPluginUpdateApplied { server_id, result }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn host_install_source_uses_remote_capability_and_trims_paths() {
        for path in ["/srv/plugin", "~/plugin", "~"] {
            assert_eq!(
                install_source(Lang::En, &format!(" {path} "), false),
                Ok(PluginInstallSource::Directory(path.into()))
            );
        }
        for source in [
            "owner/slug",
            "https://example.org/plugin.git",
            "npm:pkg",
            "./plugin",
            "~other",
        ] {
            assert!(install_source(Lang::En, source, false).is_err());
            assert_eq!(
                install_source(Lang::En, source, true),
                Ok(PluginInstallSource::Registry(source.into()))
            );
        }
    }
}
