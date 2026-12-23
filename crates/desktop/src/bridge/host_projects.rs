use super::*;
use crate::state::host_remote_data::{STALE_PROJECT_CONFIG, UNEXPECTED};
use paseo_protocol::{ProjectConfigError, ProjectConfigResult, RequiredNullable};

fn config_error(lang: Lang, error: ProjectConfigError) -> String {
    tr(
        lang,
        match error {
            ProjectConfigError::StaleProjectConfig { .. } => return STALE_PROJECT_CONFIG.into(),
            ProjectConfigError::InvalidProjectConfig => "paseo.json を解析できませんでした",
            ProjectConfigError::ProjectNotFound => "このホストにプロジェクトがありません",
            ProjectConfigError::WriteFailed => "paseo.json を保存できませんでした",
        },
    )
    .into()
}

pub(super) async fn run(connector: &ComposerConnector, command: BridgeCommand) -> BridgeEvent {
    use BridgeCommand::*;
    use SessionOutboundMessage::*;
    let id = new_request_id();
    let remove = matches!(command, HostProjectRemove { .. });
    let write = matches!(command, HostProjectConfigWrite { .. });
    let (server_id, target, request) = match command {
        HostProjectRename {
            server_id,
            project_id,
            custom_name,
        } => {
            let request = paseo_client::project_rename_request(
                &id,
                &project_id,
                custom_name.filter(|s| !s.trim().is_empty()),
            );
            (server_id, project_id, request)
        }
        HostProjectRemove {
            server_id,
            project_id,
            force,
        } => {
            let request = paseo_client::project_remove_request(&id, &project_id, force);
            (server_id, project_id, request)
        }
        HostProjectConfigRead {
            server_id,
            repo_root,
        } => {
            let request = paseo_client::read_project_config_request(&id, &repo_root);
            (server_id, repo_root, request)
        }
        HostProjectConfigWrite {
            server_id,
            repo_root,
            config,
            expected_revision,
        } => {
            let request = paseo_client::write_project_config_request(
                &id,
                &repo_root,
                config,
                RequiredNullable(expected_revision),
            );
            (server_id, repo_root, request)
        }
        _ => unreachable!(),
    };
    let config = matches!(
        request,
        SessionInboundMessage::ReadProjectConfig(_) | SessionInboundMessage::WriteProjectConfig(_)
    );
    let response = async {
        let mut client = host_client(connector, &server_id).await?;
        if remove && !client.supports_project_remove() {
            return Err(tr(
                connector.lang.get(),
                "このホストはプロジェクトの削除に対応していません",
            )
            .into());
        }
        client
            .request(request, &id)
            .await
            .map_err(|e| connected_host_error(connector.lang.get(), e))
    }
    .await;
    // request() correlates by request ID. The daemon may normalize the root,
    // so return the original directory key to the editor.
    if config {
        let result = response.and_then(|message| match message {
            ReadProjectConfigResponse { payload } if !write => match payload.result {
                ProjectConfigResult::Success {
                    config, revision, ..
                } => Ok((
                    config.0.unwrap_or_else(|| serde_json::json!({})),
                    revision.0,
                )),
                ProjectConfigResult::Failure { error, .. } => {
                    Err(config_error(connector.lang.get(), error))
                }
            },
            WriteProjectConfigResponse { payload } if write => match payload.result {
                ProjectConfigResult::Success {
                    config, revision, ..
                } => Ok((config, Some(revision))),
                ProjectConfigResult::Failure { error, .. } => {
                    Err(config_error(connector.lang.get(), error))
                }
            },
            _ => Err(tr(connector.lang.get(), UNEXPECTED).into()),
        });
        return BridgeEvent::HostProjectConfig {
            server_id,
            repo_root: target,
            result,
        };
    }
    let failed = tr(connector.lang.get(), "プロジェクトの変更に失敗しました");
    let result = response
        .map_err(RemoveProjectError::from)
        .and_then(|message| match message {
            ProjectRenameResponse { payload } if !remove && payload.project_id == target => {
                match payload.error.0 {
                    Some(error) => Err(error.into()),
                    None if payload.accepted => Ok(()),
                    None => Err(failed.to_owned().into()),
                }
            }
            ProjectRemoveResponse { payload } if remove && payload.project_id == target => {
                RemoveProjectError::response(&payload, &target, failed)
            }
            _ => Err(tr(connector.lang.get(), UNEXPECTED).to_owned().into()),
        });
    BridgeEvent::HostProjectChanged {
        server_id,
        project_id: target,
        removed: remove,
        result,
    }
}

// Remote settings have no sidebar subscription. Read the effective image after a write.
pub(super) async fn icon(
    connector: &ComposerConnector,
    server: &str,
    project: &str,
    action: ProjectAction,
) -> HostIconResult {
    use SessionOutboundMessage::*;
    let mut client = host_client(connector, server).await?;
    let error = |e| connected_host_error(connector.lang.get(), e);
    if !client.supports_project_custom_icon() {
        return Err(UNEXPECTED.into());
    }
    let id = new_request_id();
    let custom = match action {
        ProjectAction::SetIcon(source) => {
            let custom = !matches!(source, paseo_protocol::ProjectIconSource::Automatic);
            let request = paseo_client::project_icon_set_request(&id, project, source);
            let ProjectIconSetResponse { payload } =
                client.request(request, &id).await.map_err(error)?
            else {
                return Err(UNEXPECTED.into());
            };
            if let Some(message) = payload.error.as_option() {
                return Err(message.clone());
            }
            if !payload.accepted || payload.project_id != project {
                return Err(tr(connector.lang.get(), "プロジェクトの操作に失敗しました").into());
            }
            custom
        }
        ProjectAction::GetIcon if client.supports_project_list() => {
            let request = paseo_client::project_list_request(&id, None);
            let ProjectListResponse { payload } =
                client.request(request, &id).await.map_err(error)?
            else {
                return Err(UNEXPECTED.into());
            };
            payload.projects.iter().any(|p| {
                p.project_id == project && p.project_custom_icon_revision.as_value().is_some()
            })
        }
        ProjectAction::GetIcon => false,
        ProjectAction::Rename(_) => return Err(UNEXPECTED.into()),
    };
    let id = new_request_id();
    let request = paseo_client::project_icon_get_request(&id, project);
    match client.request(request, &id).await.map_err(error)? {
        ProjectIconGetResponse { payload } if payload.project_id == project => {
            if let Some(message) = payload.error.as_option() {
                return Err(message.clone());
            }
            Ok((
                payload.icon.as_option().map(|icon| icon.data.clone()),
                custom,
            ))
        }
        _ => Err(UNEXPECTED.into()),
    }
}
