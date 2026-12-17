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

/// How long an idle routed connection may sit in the pool before it is discarded.
const HOST_CLIENT_IDLE_LIMIT: Duration = Duration::from_secs(60);
/// How often idle pooled connections are checked for expiry while the UI is open.
const IDLE_POOL_PRUNE_INTERVAL: Duration = Duration::from_secs(30);

struct PoolEntry<C> {
    connection: C,
    last_used: time::Instant,
}

/// A shared connection that can hand out independent client handles.
trait PooledConnection: Clone {
    type Client;
    fn is_closed(&self) -> bool;
    fn handle_count(&self) -> usize;
    fn open_client(&self) -> Self::Client;
}

impl PooledConnection for paseo_client::SharedDaemonConnection {
    type Client = DaemonClient;

    fn is_closed(&self) -> bool {
        paseo_client::SharedDaemonConnection::is_closed(self)
    }

    fn handle_count(&self) -> usize {
        paseo_client::SharedDaemonConnection::handle_count(self)
    }

    fn open_client(&self) -> DaemonClient {
        paseo_client::SharedDaemonConnection::client(self)
    }
}

/// One multiplexed routed connection per host server id. Handles borrow the
/// connection; the connection is reused until it closes or stays idle.
#[derive(Clone)]
pub(super) struct HostClientPool {
    entries: Arc<Mutex<HashMap<String, PoolEntry<paseo_client::SharedDaemonConnection>>>>,
}

pub(super) fn host_client_pool() -> HostClientPool {
    let pool = HostClientPool {
        entries: Arc::new(Mutex::new(HashMap::new())),
    };
    spawn_idle_pool_pruner(&pool);
    pool
}

/// Periodically discards closed and long-idle connections so hosts without new
/// requests do not keep their pooled connections open. Runs only when a tokio
/// runtime is available and stops once the pool is dropped.
fn spawn_idle_pool_pruner(pool: &HostClientPool) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak = Arc::downgrade(&pool.entries);
    handle.spawn(async move {
        let mut interval = tokio::time::interval(IDLE_POOL_PRUNE_INTERVAL);
        // The first tick completes immediately; wait one interval before pruning.
        interval.tick().await;
        loop {
            interval.tick().await;
            let Some(entries) = weak.upgrade() else {
                break;
            };
            let removed = {
                let mut state = entries
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                prune_entries(&mut state, time::Instant::now())
            };
            drop(entries);
            drop(removed);
        }
    });
}

fn prune_entries<C: PooledConnection>(
    entries: &mut HashMap<String, PoolEntry<C>>,
    now: time::Instant,
) -> Vec<C> {
    let expired: Vec<String> = entries
        .iter()
        .filter(|(_, entry)| {
            entry.connection.is_closed()
                || (entry.connection.handle_count() == 0
                    && now.duration_since(entry.last_used) >= HOST_CLIENT_IDLE_LIMIT)
        })
        .map(|(server_id, _)| server_id.clone())
        .collect();
    expired
        .into_iter()
        .filter_map(|server_id| entries.remove(&server_id))
        .map(|entry| entry.connection)
        .collect()
}

/// Takes an open shared connection for `server_id` or connects a new one. Entries
/// that closed while idle are removed and replaced; if another caller connected
/// first, its connection wins and the newly connected one is dropped.
async fn acquire<C, Fut>(
    entries: &Mutex<HashMap<String, PoolEntry<C>>>,
    server_id: &str,
    connect: Fut,
) -> Result<C::Client, String>
where
    C: PooledConnection,
    Fut: std::future::Future<Output = Result<C, String>>,
{
    let (existing, stale) = {
        let mut map = entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let existing = match map.get(server_id) {
            Some(entry) if !entry.connection.is_closed() => Some(entry.connection.open_client()),
            _ => None,
        };
        let stale = if existing.is_some() {
            None
        } else {
            map.remove(server_id).map(|entry| entry.connection)
        };
        (existing, stale)
    };
    drop(stale);
    if let Some(client) = existing {
        return Ok(client);
    }
    let connection = connect.await?;
    let (client, stale) = {
        let mut map = entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match map.get(server_id) {
            Some(entry) if !entry.connection.is_closed() => {
                (entry.connection.open_client(), Some(connection))
            }
            _ => {
                let client = connection.open_client();
                let stale = map.insert(
                    server_id.to_owned(),
                    PoolEntry {
                        connection: connection.clone(),
                        last_used: time::Instant::now(),
                    },
                );
                (client, stale.map(|entry| entry.connection))
            }
        }
    };
    drop(stale);
    Ok(client)
}

/// A client handle on the host's shared connection, or a dedicated manager
/// connection. Dropping the lease records when the shared connection was last used.
pub(super) struct HostClientLease {
    client: Option<DaemonClient>,
    pool: Option<HostClientPool>,
    server_id: Option<String>,
}

impl HostClientLease {
    fn unpooled(client: DaemonClient) -> Self {
        Self {
            client: Some(client),
            pool: None,
            server_id: None,
        }
    }

    fn pooled(client: DaemonClient, pool: &HostClientPool, server_id: &str) -> Self {
        Self {
            client: Some(client),
            pool: Some(pool.clone()),
            server_id: Some(server_id.to_owned()),
        }
    }

    fn connection(&mut self) -> &mut DaemonClient {
        self.client
            .as_mut()
            .expect("host client lease holds a connection")
    }

    /// Kept for callers that mark the end of a successful use; shared handles need
    /// no discard bookkeeping.
    pub(super) fn completed(&mut self) {}

    pub(super) async fn request(
        &mut self,
        message: SessionInboundMessage,
        request_id: &str,
    ) -> Result<SessionOutboundMessage, ClientError> {
        self.connection().request(message, request_id).await
    }

    /// [`Self::request`] with its own deadline.
    pub(super) async fn request_with_timeout(
        &mut self,
        message: SessionInboundMessage,
        request_id: &str,
        deadline: Duration,
    ) -> Result<SessionOutboundMessage, ClientError> {
        self.connection()
            .request_with_timeout(message, request_id, deadline)
            .await
    }
}

impl std::ops::Deref for HostClientLease {
    type Target = DaemonClient;

    fn deref(&self) -> &DaemonClient {
        self.client
            .as_ref()
            .expect("host client lease holds a connection")
    }
}

impl std::ops::DerefMut for HostClientLease {
    fn deref_mut(&mut self) -> &mut DaemonClient {
        self.connection()
    }
}

impl Drop for HostClientLease {
    fn drop(&mut self) {
        let (Some(pool), Some(server_id)) = (self.pool.take(), self.server_id.take()) else {
            return;
        };
        let mut entries = pool
            .entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if let Some(entry) = entries.get_mut(&server_id) {
            entry.last_used = time::Instant::now();
        }
    }
}

pub(super) async fn host_client(
    connector: &ComposerConnector,
    server_id: &str,
) -> Result<HostClientLease, String> {
    if server_id == connector.manager_id {
        return manager_client(connector, server_id)
            .await
            .map(HostClientLease::unpooled);
    }
    let client = acquire(&connector.host_clients.entries, server_id, async {
        let client = DaemonClient::connect_routed(
            &connector.endpoint,
            &connector.home,
            connector.timeout,
            &connector.identity.snapshot(),
            server_id,
        )
        .await
        .map_err(|e| connected_host_error(connector.lang.get(), e))?;
        client
            .into_shared()
            .map_err(|e| connected_host_error(connector.lang.get(), e))
    })
    .await?;
    Ok(HostClientLease::pooled(
        client,
        &connector.host_clients,
        server_id,
    ))
}

/// A routed connection that stays outside the idle pool: live subscriptions and heartbeat
/// sessions subscribe and read pushes for as long as the view stays open.
pub(super) async fn host_dedicated_client(
    connector: &ComposerConnector,
    server_id: &str,
) -> Result<DaemonClient, String> {
    if server_id == connector.manager_id {
        return manager_client(connector, server_id).await;
    }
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
        client.completed();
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
            let Ok(mut client) = host_client(connector, server_id).await else {
                continue;
            };
            let Ok(worker) = status(&connector.lang, &mut client).await else {
                continue;
            };
            client.completed();
            if restart_complete(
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
    // The daemon restarts, so the connection is not returned to the idle pool.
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
    // The daemon restarts after updating, so the connection is not returned to the idle pool.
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

    #[derive(Clone)]
    struct FakeConnection {
        id: u32,
        closed: std::rc::Rc<std::cell::Cell<bool>>,
        handles: std::rc::Rc<std::cell::Cell<usize>>,
    }

    impl FakeConnection {
        fn new(id: u32, closed: bool) -> Self {
            Self {
                id,
                closed: std::rc::Rc::new(std::cell::Cell::new(closed)),
                handles: std::rc::Rc::new(std::cell::Cell::new(0)),
            }
        }
    }

    impl PooledConnection for FakeConnection {
        type Client = u32;

        fn is_closed(&self) -> bool {
            self.closed.get()
        }

        fn handle_count(&self) -> usize {
            self.handles.get()
        }

        fn open_client(&self) -> u32 {
            self.handles.set(self.handles.get() + 1);
            self.id
        }
    }

    #[tokio::test]
    async fn closed_pooled_connection_is_replaced_and_open_one_reused() {
        let start = time::Instant::now();
        let entries = Mutex::new(HashMap::from([(
            "host".to_owned(),
            PoolEntry {
                connection: FakeConnection::new(1, true),
                last_used: start,
            },
        )]));
        let created = std::rc::Rc::new(std::cell::Cell::new(0));
        let first_count = created.clone();
        let client = acquire(&entries, "host", async move {
            first_count.set(first_count.get() + 1);
            Ok(FakeConnection::new(2, false))
        })
        .await
        .expect("acquire replaces closed connection");
        assert_eq!(client, 2);
        assert_eq!(created.get(), 1);
        assert_eq!(entries.lock().unwrap()["host"].connection.id, 2);

        let second_count = created.clone();
        let reused = acquire(&entries, "host", async move {
            second_count.set(second_count.get() + 1);
            Ok(FakeConnection::new(3, false))
        })
        .await
        .expect("acquire reuses open connection");
        assert_eq!(reused, 2);
        assert_eq!(created.get(), 1);
    }

    #[tokio::test]
    async fn prune_discards_closed_and_idle_connections_without_handles() {
        let start = time::Instant::now();
        let mut entries = HashMap::from([
            (
                "closed".to_owned(),
                PoolEntry {
                    connection: FakeConnection::new(1, true),
                    last_used: start + Duration::from_secs(30),
                },
            ),
            (
                "idle".to_owned(),
                PoolEntry {
                    connection: FakeConnection::new(2, false),
                    last_used: start,
                },
            ),
            (
                "fresh".to_owned(),
                PoolEntry {
                    connection: FakeConnection::new(3, false),
                    last_used: start + Duration::from_secs(30),
                },
            ),
            (
                "active".to_owned(),
                PoolEntry {
                    connection: FakeConnection::new(4, false),
                    last_used: start,
                },
            ),
        ]);
        entries["active"].connection.handles.set(1);
        let mut removed: Vec<u32> = prune_entries(&mut entries, start + Duration::from_secs(61))
            .into_iter()
            .map(|connection| connection.id)
            .collect();
        removed.sort_unstable();
        assert_eq!(removed, vec![1, 2]);
        assert!(entries.contains_key("fresh"));
        assert!(entries.contains_key("active"));
    }
}
