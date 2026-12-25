use super::*;
use crate::state::host_remote_data::{STALE_PROJECT_CONFIG, UNEXPECTED};
use paseo_protocol::{
    FetchWorkspacesRequestPayload, PageLimit, ProjectConfigError, ProjectConfigResult,
    RequiredNullable, WorkspaceDirectoryFilter, WorkspacePageRequest,
};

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

/// Checks every workspace a removal would archive. The settings may show a host whose
/// workspaces the sidebar does not list, so they are read here.
pub(super) async fn inspect(
    connector: &ComposerConnector,
    server_id: &str,
    project_id: &str,
) -> Result<Vec<(String, Vec<paseo_protocol::WorkspaceArchiveWarning>)>, String> {
    let lang = connector.lang.get();
    let mut client = host_client(connector, server_id).await?;
    let mut names = BTreeMap::new();
    let mut cursor = None;
    loop {
        let id = new_request_id();
        let request =
            SessionInboundMessage::FetchWorkspaces(Box::new(FetchWorkspacesRequestPayload {
                include_background: client.supports_background_workspaces().then_some(true),
                request_id: id.clone(),
                filter: Some(WorkspaceDirectoryFilter {
                    project_id: Some(project_id.to_owned()),
                    ..Default::default()
                }),
                sort: None,
                page: Some(WorkspacePageRequest {
                    limit: PageLimit::new(200).map_err(|e| e.to_string())?,
                    cursor: cursor.clone(),
                }),
                subscribe: None,
                sync: None,
            }));
        let response = client
            .request(request, &id)
            .await
            .map_err(|e| connected_host_error(lang, e))?;
        let SessionOutboundMessage::FetchWorkspacesResponse { payload } = response else {
            return Err(tr(lang, UNEXPECTED).into());
        };
        names.extend(
            payload
                .entries
                .into_iter()
                .filter(|row| row.project_id.or_empty() == project_id && row.archiving_at.is_none())
                .map(|row| (row.id, row.name)),
        );
        let next = payload
            .page_info
            .next_cursor
            .into_option()
            .and_then(|next| paseo_protocol::NonEmptyString::new(next).ok());
        if !payload.page_info.has_more || next.is_none() || next == cursor {
            break;
        }
        cursor = next;
    }
    if names.is_empty() {
        return Ok(Vec::new());
    }
    let id = new_request_id();
    let ids = names.keys().cloned().collect();
    let action = WorkspaceAction::Inspect {
        key: String::new(),
        workspace_ids: ids,
    };
    let response = client
        .request(action.request(&id), &id)
        .await
        .map_err(|e| connected_host_error(lang, e))?;
    let BridgeEvent::WorkspaceAction(WorkspaceActionEvent::Inspected { result, .. }) =
        action.finish(Ok(&response), lang)
    else {
        return Err(tr(lang, UNEXPECTED).into());
    };
    Ok(result?
        .into_iter()
        .filter(|(_, warnings)| !warnings.is_empty())
        .map(|(id, warnings)| (names.get(&id).cloned().unwrap_or(id), warnings))
        .collect())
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
    let icon = read_icon(&mut client, project, connector.lang.get()).await?;
    Ok((icon, custom))
}

async fn read_icon(
    client: &mut DaemonClient,
    project: &str,
    lang: Lang,
) -> Result<Option<String>, String> {
    let id = new_request_id();
    let request = paseo_client::project_icon_get_request(&id, project);
    let response = client.request(request, &id).await;
    match response.map_err(|e| connected_host_error(lang, e))? {
        SessionOutboundMessage::ProjectIconGetResponse { payload }
            if payload.project_id == project =>
        {
            if let Some(message) = payload.error.as_option() {
                return Err(message.clone());
            }
            Ok(payload.icon.as_option().map(|icon| icon.data.clone()))
        }
        _ => Err(UNEXPECTED.into()),
    }
}

/// Reads the icons over one connection. One that is not answered was not read.
pub(super) async fn icons(
    connector: &ComposerConnector,
    server: &str,
    icons: Vec<(String, ProjectIconReply)>,
    waker: &BridgeWaker,
) {
    let client = host_client(connector, server).await.ok();
    let client = client.filter(|client| client.supports_project_custom_icon());
    let Some(mut client) = client else {
        drop(icons);
        waker();
        return;
    };
    for (project, reply) in icons {
        reply.send(read_icon(&mut client, &project, connector.lang.get()).await);
        waker();
    }
}
