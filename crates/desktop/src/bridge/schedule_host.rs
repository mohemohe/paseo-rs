//! Host-scoped schedule requests use a dedicated connection, separate from workspace subscriptions.
use super::{
    AgentSnapshot, BridgeEvent, ComposerConnector, DaemonClient, FetchAgentsRequestPayload,
    ScheduleReply, ScheduleRequest, SessionInboundMessage, SessionOutboundMessage, bridge_composer,
    client_error_parts, execute_schedule, host_client, new_request_id, project_infos,
};
use crate::schedules::{AgentDirectory, ScheduleMetadata};
use std::collections::{BTreeMap, BTreeSet};

pub(super) async fn dispatch(
    connector: ComposerConnector,
    server_id: String,
    request: ScheduleRequest,
) -> BridgeEvent {
    let result = match host_client(&connector, &server_id).await {
        Ok(mut client) => {
            let result = execute_schedule(&mut client, &request)
                .await
                .map_err(|error| client_error_parts(connector.lang.get(), error).1);
            client.completed();
            result
        }
        Err(message) => Err(message),
    };
    BridgeEvent::Schedule(server_id, request, result)
}

pub(super) fn agent_entry(agent: &AgentSnapshot) -> (String, (String, String)) {
    (
        agent.id.clone(),
        (
            agent.title.as_option().cloned().unwrap_or_default(),
            agent.provider.clone(),
        ),
    )
}

/// Directory and catalog permissions can differ from schedule permissions. A failed agent
/// lookup must leave readiness unknown, otherwise every heartbeat would appear orphaned.
pub(super) async fn agent_pages(
    client: &mut DaemonClient,
    mut cursor: Option<paseo_protocol::NonEmptyString>,
) -> Option<AgentDirectory> {
    let mut agents = BTreeMap::new();
    loop {
        let id = new_request_id();
        let request = SessionInboundMessage::FetchAgents(Box::new(FetchAgentsRequestPayload {
            request_id: id.clone(),
            scope: None,
            include_background: client.supports_background_workspaces().then_some(true),
            filter: None,
            order: None,
            sort: None,
            page: Some(paseo_protocol::PageRequest {
                limit: paseo_protocol::PageLimit::new(200).ok()?,
                cursor: cursor.clone(),
            }),
            subscribe: None,
            sync: None,
        }));
        let SessionOutboundMessage::FetchAgentsResponse { payload } =
            client.request(request, &id).await.ok()?
        else {
            return None;
        };
        agents.extend(payload.entries.iter().map(|row| agent_entry(&row.agent)));
        if !payload.page_info.has_more {
            return Some(agents);
        }
        let next =
            paseo_protocol::NonEmptyString::new(payload.page_info.next_cursor.into_option()?)
                .ok()?;
        if cursor.as_ref() == Some(&next) {
            return None;
        }
        cursor = Some(next);
    }
}

pub(super) async fn metadata(client: &mut DaemonClient) -> ScheduleReply {
    let agents = agent_pages(client, None).await;
    let mut listed = Vec::new();
    if client.supports_project_list() {
        let id = new_request_id();
        if let Ok(SessionOutboundMessage::ProjectListResponse { payload }) = client
            .request(paseo_client::project_list_request(&id, None), &id)
            .await
        {
            listed = payload.projects;
        }
    }
    let id = new_request_id();
    let mut workspaces = Vec::new();
    if let Ok(SessionOutboundMessage::FetchWorkspacesResponse { payload }) = client
        .request(paseo_client::fetch_workspaces_request(&id, None), &id)
        .await
    {
        listed.extend(payload.empty_projects);
        workspaces = payload.entries;
    }
    let projects: BTreeMap<_, _> = project_infos(
        client.server_info().server_id.as_str(),
        &listed,
        &workspaces,
    )
    .into_iter()
    .map(|project| (project.root_path, project.name))
    .collect();
    let paths = projects
        .keys()
        .cloned()
        .chain(
            workspaces
                .into_iter()
                .map(|workspace| workspace.workspace_directory),
        )
        .filter(|path| !path.is_empty())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    let (catalogs, icons) =
        match bridge_composer::fetch_providers(client, None, 0, None, None).await {
            BridgeEvent::ProvidersLoaded {
                catalogs, icons, ..
            } => (catalogs, Some(icons)),
            _ => (Vec::new(), None),
        };
    ScheduleReply::Metadata(Box::new(ScheduleMetadata {
        agents,
        paths,
        projects,
        catalogs,
        icons,
    }))
}
