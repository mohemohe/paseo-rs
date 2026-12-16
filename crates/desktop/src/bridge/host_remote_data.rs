//! Read-only snapshots on a short-lived route. No manager subscriptions or cursors.
use super::*;
use crate::state::host_remote_data::{HostRemoteData, RemoteProject, TIMEOUT, UNEXPECTED};
use paseo_protocol::workspace::FetchWorkspacesResponsePayload;

pub(super) async fn fetch(connector: &ComposerConnector, server_id: String) -> BridgeEvent {
    let data = match host_client(connector, &server_id).await {
        Ok(mut client) => {
            let snapshot = workspaces(&connector.lang, &mut client).await;
            let projects =
                projects(&connector.lang, &mut client, &server_id, snapshot.as_ref()).await;
            let workspaces =
                snapshot.map(|page| count(page.page_info.total_count, page.entries.len()));
            let agents = agents(&connector.lang, &mut client).await;
            let plugins = plugins(&connector.lang, &mut client).await;
            let usage = time::timeout(connector.timeout, usage(&connector.lang, &mut client))
                .await
                .unwrap_or_else(|_| Err(TIMEOUT.into()));
            HostRemoteData {
                projects: Some(projects),
                workspaces: Some(workspaces),
                agents: Some(agents),
                plugins: Some(plugins),
                usage: Some(usage),
            }
        }
        Err(message) => HostRemoteData::failed(message),
    };
    BridgeEvent::HostRemoteData {
        server_id,
        data: Box::new(data),
    }
}

fn count(total: Option<u64>, returned: usize) -> usize {
    total
        .and_then(|n| usize::try_from(n).ok())
        .unwrap_or(returned)
}

async fn workspaces(
    lang: &LangHandle,
    client: &mut DaemonClient,
) -> Result<FetchWorkspacesResponsePayload, String> {
    let request_id = new_request_id();
    let request = SessionInboundMessage::FetchWorkspaces(Box::new(FetchWorkspacesRequestPayload {
        include_background: client.supports_background_workspaces().then_some(true),
        request_id: request_id.clone(),
        filter: None,
        sort: None,
        page: None,
        subscribe: None,
        sync: None,
    }));
    match client
        .request(request, &request_id)
        .await
        .map_err(|e| connected_host_error(lang.get(), e))?
    {
        SessionOutboundMessage::FetchWorkspacesResponse { payload } => Ok(*payload),
        _ => Err(UNEXPECTED.into()),
    }
}

async fn agents(lang: &LangHandle, client: &mut DaemonClient) -> Result<usize, String> {
    let request_id = new_request_id();
    let request = SessionInboundMessage::FetchAgents(Box::new(FetchAgentsRequestPayload {
        request_id: request_id.clone(),
        scope: None,
        include_background: client.supports_background_workspaces().then_some(true),
        filter: None,
        order: None,
        sort: None,
        page: None,
        subscribe: None,
        sync: None,
    }));
    match client
        .request(request, &request_id)
        .await
        .map_err(|e| connected_host_error(lang.get(), e))?
    {
        SessionOutboundMessage::FetchAgentsResponse { payload } => {
            Ok(count(payload.page_info.total_count, payload.entries.len()))
        }
        _ => Err(UNEXPECTED.into()),
    }
}

async fn projects(
    lang: &LangHandle,
    client: &mut DaemonClient,
    server_id: &str,
    snapshot: Result<&FetchWorkspacesResponsePayload, &String>,
) -> Result<Vec<RemoteProject>, String> {
    let listed = if client.supports_project_list() {
        let request_id = new_request_id();
        let request = paseo_client::project_list_request(&request_id, None);
        match client
            .request(request, &request_id)
            .await
            .map_err(|e| connected_host_error(lang.get(), e))?
        {
            SessionOutboundMessage::ProjectListResponse { payload } => payload.projects,
            _ => return Err(UNEXPECTED.into()),
        }
    } else {
        // Older hosts only list project parents in the workspace snapshot.
        snapshot.map_err(Clone::clone)?.empty_projects.clone()
    };
    let page = snapshot.ok();
    let workspaces = page.map_or(&[][..], |p| p.entries.as_slice());
    // Neither a partial page nor a failed directory fetch proves a project is empty.
    let complete = page.is_some_and(|p| !p.page_info.has_more);
    let mut counts = HashMap::new();
    for workspace in workspaces {
        *counts
            .entry(workspace.project_id.as_str())
            .or_insert(0usize) += 1;
    }
    Ok(project_infos(
        server_id,
        &listed,
        workspaces.iter().filter(|w| w.background != Some(true)),
    )
    .into_iter()
    .map(|project| RemoteProject {
        workspace_count: complete
            .then(|| counts.get(project.id.as_str()).copied().unwrap_or_default()),
        id: project.id,
        name: project.name,
        root_path: project.root_path,
    })
    .collect())
}

async fn plugins(
    lang: &LangHandle,
    client: &mut DaemonClient,
) -> Result<Vec<PluginInstallation>, String> {
    match list_plugins_control_events(lang, client).await.pop() {
        Some(ControlEvent::PluginsListed { plugins }) => {
            Ok(plugins.into_iter().map(plugin_installation).collect())
        }
        Some(ControlEvent::PluginListFailed { code, message }) => {
            Err(daemon_error_message(code, message))
        }
        _ => Err(UNEXPECTED.into()),
    }
}

async fn usage(
    lang: &LangHandle,
    client: &mut DaemonClient,
) -> Result<Vec<UsageReportView>, String> {
    if !client.supports_usage_reports() {
        return Ok(Vec::new());
    }
    // The modern protocol streams updates before the final response. Keep a
    // route-local accumulator for both those updates and the legacy snapshot.
    let mut reports = SidebarRequests::new(lang.clone());
    reports.legacy_usage = !client.supports_usage_sources();
    client
        .send(reports.usage_request(false))
        .await
        .map_err(|e| connected_host_error(lang.get(), e))?;
    loop {
        let message = client
            .next_session_message()
            .await
            .map_err(|e| connected_host_error(lang.get(), e))?;
        let Some(mut observed) = reports.observe(&message) else {
            continue;
        };
        if !reports.usage_pending() {
            return match observed.events.pop() {
                Some(BridgeEvent::UsageReports { reports }) => Ok(reports),
                Some(BridgeEvent::UsageFailed { message }) => Err(message),
                _ => Err(UNEXPECTED.into()),
            };
        }
    }
}
