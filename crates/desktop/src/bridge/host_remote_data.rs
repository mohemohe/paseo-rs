//! Read-only snapshots on a short-lived route, plus the live workspace subscription that
//! keeps a non-displayed host's sidebar directory current.
use super::*;
use crate::agent_usage::AgentRef;
use crate::state::HostWorkspaceDirectory;
use crate::state::host_remote_data::{HostRemoteData, RemoteProject, TIMEOUT, UNEXPECTED};
use paseo_protocol::FetchAgentsResponsePayload;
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
            // An outer timeout can cancel the send itself; only a completed exchange
            // lets the connection return to the idle pool.
            let usage =
                match time::timeout(connector.timeout, usage(&connector.lang, &mut client)).await {
                    Ok(usage) => {
                        client.completed();
                        usage
                    }
                    Err(_) => Err(TIMEOUT.into()),
                };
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

/// Route information for a host connection, without the session-scoped subscription manager.
#[derive(Clone)]
struct Route {
    lang: LangHandle,
    manager_id: String,
    identity: ManagerIdentity,
    endpoint: String,
    home: PathBuf,
    timeout: Duration,
}

impl Route {
    fn of(connector: &ComposerConnector) -> Self {
        Self {
            lang: connector.lang.clone(),
            manager_id: connector.manager_id.clone(),
            identity: connector.identity.clone(),
            endpoint: connector.endpoint.clone(),
            home: connector.home.clone(),
            timeout: connector.timeout,
        }
    }

    async fn connect(&self, server_id: &str) -> Result<DaemonClient, String> {
        let identity = self.identity.snapshot();
        if server_id == self.manager_id {
            let client = DaemonClient::connect(&self.endpoint, &self.home, self.timeout, &identity)
                .await
                .map_err(|error| error.to_string())?;
            if client.server_info().server_id.as_str() != server_id {
                return Err(tr(self.lang.get(), "接続先のホストが変更されました").into());
            }
            Ok(client)
        } else {
            DaemonClient::connect_routed(
                &self.endpoint,
                &self.home,
                self.timeout,
                &identity,
                server_id,
            )
            .await
            .map_err(|error| connected_host_error(self.lang.get(), error))
        }
    }
}

type Emit = Arc<dyn Fn(BridgeEvent) + Send + Sync>;

/// Keeps one live workspace subscription for each non-displayed host directory.
#[derive(Clone)]
pub(super) struct HostDirectories {
    inner: Arc<HostDirectorySubscriptions>,
}

struct HostDirectorySubscriptions {
    emit: Emit,
    tasks: Mutex<HashMap<String, tokio::task::JoinHandle<()>>>,
}

impl Drop for HostDirectorySubscriptions {
    fn drop(&mut self) {
        let tasks = std::mem::take(
            &mut *self
                .tasks
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        );
        for (_, task) in tasks {
            task.abort();
        }
    }
}

impl HostDirectories {
    pub(super) fn new(events: Sender<BridgeEvent>, waker: BridgeWaker) -> Self {
        let emit: Emit = Arc::new(move |event| {
            let _ = super::emit(&events, &waker, event);
        });
        Self {
            inner: Arc::new(HostDirectorySubscriptions {
                emit,
                tasks: Mutex::new(HashMap::new()),
            }),
        }
    }

    fn is_active(&self, server_id: &str) -> bool {
        self.inner
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(server_id)
            .is_some_and(|task| !task.is_finished())
    }

    /// Stops subscriptions for hosts that are no longer registered with the manager.
    pub(super) fn retain_hosts(&self, manager_id: &str, hosts: &[paseo_protocol::ConnectedHost]) {
        let mut tasks = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        tasks.retain(|server_id, task| {
            let registered = server_id == manager_id
                || hosts
                    .iter()
                    .any(|host| host.server_id.as_option().is_some_and(|id| id == server_id));
            if !registered {
                task.abort();
            }
            registered && !task.is_finished()
        });
    }

    fn adopt(
        &self,
        route: Route,
        server_id: String,
        client: DaemonClient,
        subscription_id: String,
    ) {
        let emit = self.inner.emit.clone();
        let task = tokio::spawn(run_subscription(
            route,
            server_id.clone(),
            client,
            subscription_id,
            emit,
        ));
        let previous = self
            .inner
            .tasks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(server_id, task);
        if let Some(previous) = previous {
            previous.abort();
        }
    }
}

/// The sidebar directory (workspaces, their agents and projects) of a host that is not
/// currently displayed. The first read subscribes to that host's workspace changes so later
/// additions and removals refresh the snapshot (#622).
pub(super) async fn directory(connector: &ComposerConnector, server_id: String) -> BridgeEvent {
    let route = Route::of(connector);
    let result = if connector.host_directories.is_active(&server_id) {
        read_snapshot(&route, &server_id).await
    } else {
        read_subscribed(&route, &connector.host_directories, &server_id).await
    };
    BridgeEvent::HostWorkspaceDirectory { server_id, result }
}

async fn read_snapshot(route: &Route, server_id: &str) -> Result<HostWorkspaceDirectory, String> {
    let mut client = route.connect(server_id).await?;
    let result = read_directory(&route.lang, &mut client, server_id, false)
        .await
        .map(|(directory, _)| directory);
    client.close().await;
    result
}

async fn read_subscribed(
    route: &Route,
    hosts: &HostDirectories,
    server_id: &str,
) -> Result<HostWorkspaceDirectory, String> {
    let mut client = route.connect(server_id).await?;
    match read_directory(&route.lang, &mut client, server_id, true).await {
        Ok((directory, subscription_id)) => {
            if let Some(subscription_id) = subscription_id {
                hosts.adopt(route.clone(), server_id.to_owned(), client, subscription_id);
            } else {
                client.close().await;
            }
            Ok(directory)
        }
        Err(error) => {
            client.close().await;
            Err(error)
        }
    }
}

/// Watches one host's workspace subscription and refreshes its directory on each change.
///
/// Like upstream's per-host client, a dropped subscription socket is re-established with
/// backoff while the host stays registered. The snapshot read when resubscribing carries the
/// changes missed while the connection was down.
async fn run_subscription(
    route: Route,
    server_id: String,
    mut client: DaemonClient,
    mut subscription_id: String,
    emit: Emit,
) {
    let mut backoff = super::AUXILIARY_RECONNECT_INITIAL;
    'connection: loop {
        loop {
            let message = match client.next_session_message().await {
                Ok(message) => message,
                Err(_) => break,
            };
            let belongs = match message {
                SessionOutboundMessage::WorkspaceUpdate { payload } => match *payload {
                    WorkspaceUpdateKind::Upsert {
                        subscription_id: update_id,
                        ..
                    }
                    | WorkspaceUpdateKind::Remove {
                        subscription_id: update_id,
                        ..
                    } => subscription_routes(&subscription_id, update_id.as_ref()),
                },
                // A project without workspaces changes without a workspace update.
                SessionOutboundMessage::ProjectUpdate { .. } => true,
                _ => false,
            };
            if !belongs {
                continue;
            }
            let result = read_snapshot(&route, &server_id).await;
            emit(BridgeEvent::HostWorkspaceDirectory {
                server_id: server_id.clone(),
                result,
            });
        }
        client.close().await;
        loop {
            time::sleep(backoff).await;
            backoff = (backoff * 2).min(super::AUXILIARY_RECONNECT_MAX);
            let Ok(mut next) = route.connect(&server_id).await else {
                continue;
            };
            let (directory, next_subscription) =
                match read_directory(&route.lang, &mut next, &server_id, true).await {
                    Ok(read) => read,
                    Err(_) => {
                        next.close().await;
                        continue;
                    }
                };
            emit(BridgeEvent::HostWorkspaceDirectory {
                server_id: server_id.clone(),
                result: Ok(directory),
            });
            let Some(next_subscription) = next_subscription else {
                // The host no longer offers a subscription: the snapshot was the last word.
                next.close().await;
                return;
            };
            client = next;
            subscription_id = next_subscription;
            backoff = super::AUXILIARY_RECONNECT_INITIAL;
            continue 'connection;
        }
    }
}

fn subscription_routes(expected: &str, received: Option<&String>) -> bool {
    match received {
        Some(id) => id.as_str() == expected,
        // Legacy hosts do not tag directory updates with the listener id.
        None => true,
    }
}

/// What the plugins read of a host that is not displayed.
fn host_entities(
    lang: &LangHandle,
    server_id: &str,
    page: &FetchWorkspacesResponsePayload,
    agents: Vec<AgentSnapshot>,
    projects: &[WorkspaceProjectDescriptor],
) -> paseo_plugin_ui::PluginEntities {
    let agents = agents.into_iter().map(|agent| (agent, None)).collect();
    let workspaces = page.entries.clone();
    let mut directory =
        super::saved_directory::listed(server_id.to_owned(), lang, workspaces, agents);
    let projects = projects.iter().cloned();
    let projects = projects.map(|project| (project.project_id.clone(), project));
    directory.projects.rows.extend(projects);
    super::plugin_entities::plugin_entities(&directory)
}

async fn read_directory(
    lang: &LangHandle,
    client: &mut DaemonClient,
    server_id: &str,
    subscribe: bool,
) -> Result<(HostWorkspaceDirectory, Option<String>), String> {
    // Read the other snapshots first so the workspace subscription request is the last one on
    // this connection; its response snapshot then covers anything created in between and no
    // subsequent request can discard the updates that follow.
    if subscribe {
        // A host without these events still sends the updates of workspaces.
        let events = [SessionEventSubscription::ProjectUpdate];
        let _ = client.observe_events(&events, None).await;
    }
    let supports_project_list = client.supports_project_list();
    let listed = if supports_project_list {
        Some(project_list(lang, client).await)
    } else {
        None
    };
    let agents = agent_snapshots(lang, client).await.unwrap_or_default();
    let (page, subscription_id) = directory_workspaces(lang, client, subscribe).await?;
    let listed = match listed {
        Some(Ok(listed)) => listed,
        // A failed project list still leaves the workspace's own project fields.
        Some(Err(_)) => Vec::new(),
        // Older hosts only list project parents in the workspace snapshot.
        None => page.empty_projects.clone(),
    };
    let workspaces = page
        .entries
        .iter()
        .filter(|workspace| workspace.background != Some(true));
    let projects = project_infos(server_id, &listed, workspaces.clone())
        .into_iter()
        .map(|project| ProjectInfo {
            id: project.id,
            name: project.name,
            root_path: project.root_path,
            view_key: project.view_key,
            non_git: project.non_git,
        })
        .collect();
    let icon_revisions = listed
        .iter()
        .filter_map(|project| {
            let revision = project.project_icon_revision.clone()?;
            Some((project.project_id.clone(), revision))
        })
        .collect();
    let entities = host_entities(lang, server_id, &page, agents.clone(), &listed);
    let lang = lang.get();
    let mut by_workspace: BTreeMap<String, Vec<&AgentSnapshot>> = BTreeMap::new();
    for snapshot in &agents {
        if snapshot.archived_at.as_value().is_some() {
            continue;
        }
        if let Some(workspace_id) = agent_workspace(snapshot, &page) {
            by_workspace.entry(workspace_id).or_default().push(snapshot);
        }
    }
    let workspaces = page
        .entries
        .iter()
        .map(|descriptor| {
            let mut snapshots = by_workspace.remove(&descriptor.id).unwrap_or_default();
            snapshots.sort_by_cached_key(|snapshot| {
                (
                    crate::sidebar_model::iso_millis(&snapshot.created_at),
                    snapshot.id.as_str(),
                )
            });
            let agents = snapshots
                .into_iter()
                .map(|snapshot| agent_session(lang, snapshot))
                .collect();
            workspace_from_descriptor(server_id, descriptor, agents)
        })
        .collect();
    Ok((
        HostWorkspaceDirectory {
            workspaces,
            projects,
            entities: entities.into(),
            loaded: true,
            machine_kind: client.server_info().machine_kind.as_value().cloned(),
            icon_revisions,
        },
        subscription_id,
    ))
}

fn workspace_from_descriptor(
    server_id: &str,
    workspace: &WorkspaceDescriptor,
    agents: Vec<AgentSession>,
) -> Workspace {
    let facts = descriptor_facts(workspace);
    Workspace {
        server_id: server_id.to_owned(),
        id: workspace.id.clone(),
        name: workspace.name.clone(),
        project_name: facts.project_name,
        forge: workspace.forge.clone(),
        forge_web: workspace.forge_web.clone(),
        git_project: workspace.project_kind.as_option()
            == Some(&paseo_protocol::workspace::ProjectKind::Git),
        project_id: workspace.project_id.or_empty().to_owned(),
        project_root_path: workspace.project_root_path.or_empty().to_owned(),
        path: workspace.workspace_directory.clone(),
        title: facts.title,
        branch: facts.branch,
        kind: facts.kind,
        pinned_at: workspace.pinned_at.as_value().cloned(),
        labels: workspace.labels.clone().unwrap_or_default(),
        archiving_at: workspace.archiving_at.clone(),
        server_status: facts.server_status,
        waiting_on: workspace.waiting_on.unwrap_or(0),
        heartbeat_count: workspace.heartbeat_count.unwrap_or(0),
        status_entered_at: workspace.status_entered_at.clone(),
        last_user_message_at: workspace.last_user_message_at.clone(),
        created_at: workspace.created_at.clone(),
        activity_at: workspace.activity_at.as_option().cloned(),
        diff_stat: facts.diff_stat,
        pull_request: facts.pull_request,
        git: facts.git,
        background: workspace.background.unwrap_or(false),
        agents,
    }
}

fn agent_workspace(
    snapshot: &AgentSnapshot,
    page: &FetchWorkspacesResponsePayload,
) -> Option<String> {
    if let Some(id) = snapshot
        .workspace_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        && page.entries.iter().any(|workspace| workspace.id == id)
    {
        return Some(id.to_owned());
    }
    page.entries
        .iter()
        .filter(|workspace| workspace.workspace_directory == snapshot.cwd)
        .min_by_key(|workspace| workspace.background == Some(true))
        .map(|workspace| workspace.id.clone())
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
    workspaces_with(lang, client, None).await
}

/// Reads the workspace snapshot and, when asked, keeps the subscription open for updates.
async fn directory_workspaces(
    lang: &LangHandle,
    client: &mut DaemonClient,
    subscribe: bool,
) -> Result<(FetchWorkspacesResponsePayload, Option<String>), String> {
    let subscribe_request = subscribe.then(|| client.subscribe_request());
    let requested = subscribe_request
        .as_ref()
        .and_then(|subscribe| subscribe.subscription_id.clone());
    match workspaces_with(lang, client, subscribe_request).await {
        Ok(page) => {
            let subscription_id = page.subscription_id.as_value().cloned().or(requested);
            Ok((page, subscription_id))
        }
        // A host that rejects the subscription still has a plain snapshot.
        Err(_) if subscribe => workspaces(lang, client).await.map(|page| (page, None)),
        Err(error) => Err(error),
    }
}

async fn workspaces_with(
    lang: &LangHandle,
    client: &mut DaemonClient,
    subscribe: Option<SubscribeRequest>,
) -> Result<FetchWorkspacesResponsePayload, String> {
    let include_background = client.supports_background_workspaces().then_some(true);
    directory_pages::workspaces(client, include_background, subscribe)
        .await
        .map_err(|e| connected_host_error(lang.get(), e))
}

async fn agents(lang: &LangHandle, client: &mut DaemonClient) -> Result<usize, String> {
    let payload = agents_payload(lang, client).await?;
    Ok(count(payload.page_info.total_count, payload.entries.len()))
}

async fn agent_snapshots(
    lang: &LangHandle,
    client: &mut DaemonClient,
) -> Result<Vec<AgentSnapshot>, String> {
    Ok(agents_payload(lang, client)
        .await?
        .entries
        .into_iter()
        .map(|entry| entry.agent)
        .collect())
}

async fn agents_payload(
    lang: &LangHandle,
    client: &mut DaemonClient,
) -> Result<FetchAgentsResponsePayload, String> {
    directory_pages::agents(client)
        .await
        .map_err(|e| connected_host_error(lang.get(), e))
}

async fn project_list(
    lang: &LangHandle,
    client: &mut DaemonClient,
) -> Result<Vec<WorkspaceProjectDescriptor>, String> {
    let request_id = new_request_id();
    let request = paseo_client::project_list_request(&request_id, None);
    match client
        .request(request, &request_id)
        .await
        .map_err(|e| connected_host_error(lang.get(), e))?
    {
        SessionOutboundMessage::ProjectListResponse { payload } => Ok(payload.projects),
        _ => Err(UNEXPECTED.into()),
    }
}

async fn listed_projects(
    lang: &LangHandle,
    client: &mut DaemonClient,
    snapshot: Result<&FetchWorkspacesResponsePayload, &String>,
) -> Result<Vec<WorkspaceProjectDescriptor>, String> {
    if client.supports_project_list() {
        project_list(lang, client).await
    } else {
        // Older hosts only list project parents in the workspace snapshot.
        snapshot
            .map(|page| page.empty_projects.clone())
            .map_err(Clone::clone)
    }
}

async fn projects(
    lang: &LangHandle,
    client: &mut DaemonClient,
    server_id: &str,
    snapshot: Result<&FetchWorkspacesResponsePayload, &String>,
) -> Result<Vec<RemoteProject>, String> {
    let listed = listed_projects(lang, client, snapshot).await?;
    let page = snapshot.ok();
    let workspaces = page.map_or(&[][..], |p| p.entries.as_slice());
    // A failed directory fetch does not prove a project is empty.
    let complete = page.is_some();
    let mut counts = HashMap::new();
    for workspace in workspaces {
        *counts
            .entry(workspace.project_id.or_empty())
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

/// Reads the usage of the account an agent of another host runs under, streaming each report.
pub(super) async fn agent_usage(
    connector: &ComposerConnector,
    agent: AgentRef,
    request_id: u64,
    force: bool,
    mut emit: impl FnMut(BridgeEvent),
) {
    // A source may spend its whole fetch deadline on the vendor.
    let timeout = connector.timeout.max(Duration::from_secs(30));
    let read = agent_usage_reports(connector, agent.clone(), request_id, force, &mut emit);
    let error = match time::timeout(timeout, read).await {
        Ok(Ok(error)) => error,
        Ok(Err(message)) => Some(message),
        Err(_) => Some(tr(connector.lang.get(), TIMEOUT).to_owned()),
    };
    emit(BridgeEvent::AgentUsageFinished {
        agent,
        request_id,
        error,
    });
}

/// The host's own error, if it sent one.
async fn agent_usage_reports(
    connector: &ComposerConnector,
    agent: AgentRef,
    request_id: u64,
    force: bool,
    emit: &mut impl FnMut(BridgeEvent),
) -> Result<Option<String>, String> {
    let lang = &connector.lang;
    let server_id = agent.server_id.clone().unwrap_or_default();
    let mut client = host_client(connector, &server_id).await?;
    if !client.supports_usage_sources() {
        client.completed();
        return Ok(None);
    }
    let mut reads = SidebarRequests::new(lang.clone());
    client
        .send(reads.agent_usage_request(agent, request_id, force))
        .await
        .map_err(|e| connected_host_error(lang.get(), e))?;
    loop {
        let message = client
            .next_session_message()
            .await
            .map_err(|e| connected_host_error(lang.get(), e))?;
        for event in reads.observe(&message).into_iter().flat_map(|o| o.events) {
            if let BridgeEvent::AgentUsageFinished { error, .. } = event {
                client.completed();
                return Ok(error);
            }
            emit(event);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::sidebar_model::{CheckSummary, PrState};

    #[test]
    fn remote_rows_carry_git_pull_request_and_counts() {
        let path = crate::test_paths::manifest_dir()
            .join("../../tests/fixtures/protocol/workspace_update_git_runtime.json");
        let mut frame: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        let mut value = frame["message"]["payload"]["workspace"].take();
        value["waitingOn"] = 2.into();
        value["heartbeatCount"] = 1.into();
        let descriptor: WorkspaceDescriptor = serde_json::from_value(value.clone()).unwrap();
        let row = workspace_from_descriptor("remote", &descriptor, Vec::new());
        assert_eq!(row.branch.as_deref(), Some("feature/libesim-317"));
        let pull_request = row.pull_request.unwrap();
        assert_eq!(pull_request.number, Some(366));
        assert_eq!(pull_request.state, PrState::Merged);
        assert_eq!(pull_request.checks, Some(CheckSummary::Passed));
        assert_eq!((row.waiting_on, row.heartbeat_count), (2, 1));

        // Hosts that predate the counts leave them out.
        let fields = value.as_object_mut().unwrap();
        fields.remove("waitingOn");
        fields.remove("heartbeatCount");
        let descriptor: WorkspaceDescriptor = serde_json::from_value(value).unwrap();
        let row = workspace_from_descriptor("remote", &descriptor, Vec::new());
        assert_eq!((row.waiting_on, row.heartbeat_count), (0, 0));
    }
}
