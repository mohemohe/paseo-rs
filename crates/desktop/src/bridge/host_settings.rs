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
/// Idle routed connections kept per host; concurrent requests open their own.
const MAX_IDLE_HOST_CLIENTS: usize = 2;

pub(super) struct IdleEntry<T> {
    client: T,
    idle_since: time::Instant,
}

/// Idle routed connections keyed by host server id. A connection is handed to one
/// request at a time and returned by its [`HostClientLease`].
pub(super) struct IdlePool<T> {
    idle: HashMap<String, Vec<IdleEntry<T>>>,
}

impl<T> Default for IdlePool<T> {
    fn default() -> Self {
        Self {
            idle: HashMap::new(),
        }
    }
}

impl<T> IdlePool<T> {
    /// Takes the most recently returned usable client for `server_id`, discarding
    /// closed or expired entries. Callers must not hold the pool lock across awaits.
    pub(super) fn take(
        &mut self,
        server_id: &str,
        now: time::Instant,
        max_idle: Duration,
        is_closed: impl Fn(&T) -> bool,
    ) -> Option<T> {
        let entries = self.idle.get_mut(server_id)?;
        let mut taken = None;
        while let Some(entry) = entries.pop() {
            if is_closed(&entry.client) || now.duration_since(entry.idle_since) >= max_idle {
                continue;
            }
            taken = Some(entry.client);
            break;
        }
        if entries.is_empty() {
            self.idle.remove(server_id);
        }
        taken
    }

    /// Returns a client to the pool unless it is closed, the host already has `limit`
    /// idle clients, or after pruning expired and closed entries there is no room.
    pub(super) fn put(
        &mut self,
        server_id: &str,
        client: T,
        now: time::Instant,
        max_idle: Duration,
        limit: usize,
        is_closed: impl Fn(&T) -> bool,
    ) -> bool {
        if is_closed(&client) {
            return false;
        }
        let entries = self.idle.entry(server_id.to_owned()).or_default();
        entries.retain(|entry| {
            !is_closed(&entry.client) && now.duration_since(entry.idle_since) < max_idle
        });
        if entries.len() >= limit {
            return false;
        }
        entries.push(IdleEntry {
            client,
            idle_since: now,
        });
        true
    }

    /// Removes closed and expired entries across all hosts and drops hosts left
    /// with no idle entries. Returns the discarded clients so the caller can drop
    /// them after releasing the pool lock.
    pub(super) fn prune(
        &mut self,
        now: time::Instant,
        max_idle: Duration,
        is_closed: impl Fn(&T) -> bool,
    ) -> Vec<T> {
        let mut removed = Vec::new();
        self.idle.retain(|_, entries| {
            let mut kept = Vec::with_capacity(entries.len());
            for entry in entries.drain(..) {
                if is_closed(&entry.client) || now.duration_since(entry.idle_since) >= max_idle {
                    removed.push(entry.client);
                } else {
                    kept.push(entry);
                }
            }
            *entries = kept;
            !entries.is_empty()
        });
        removed
    }
}

/// How often idle pooled connections are checked for expiry while the UI is open.
const IDLE_POOL_PRUNE_INTERVAL: Duration = Duration::from_secs(30);

pub(super) type HostClientPool = Arc<Mutex<IdlePool<DaemonClient>>>;

pub(super) fn host_client_pool() -> HostClientPool {
    let pool = Arc::new(Mutex::new(IdlePool::default()));
    spawn_idle_pool_pruner(&pool);
    pool
}

/// Periodically discards expired and closed idle connections so hosts without new
/// requests do not keep their pooled connections open. Runs only when a tokio
/// runtime is available and stops once the pool is dropped.
fn spawn_idle_pool_pruner(pool: &HostClientPool) {
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        return;
    };
    let weak = Arc::downgrade(pool);
    handle.spawn(async move {
        let mut interval = tokio::time::interval(IDLE_POOL_PRUNE_INTERVAL);
        // The first tick completes immediately; wait one interval before pruning.
        interval.tick().await;
        loop {
            interval.tick().await;
            let Some(pool) = weak.upgrade() else {
                break;
            };
            let removed = {
                let mut state = pool
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                state.prune(
                    time::Instant::now(),
                    HOST_CLIENT_IDLE_LIMIT,
                    DaemonClient::is_closed,
                )
            };
            drop(pool);
            drop(removed);
        }
    });
}

/// A routed connection borrowed from the host's idle pool, or a dedicated manager
/// connection. Returning it to the pool happens on drop only when every use finished
/// normally; a request cancelled mid-flight (timeout, `select!`, abort) leaves the
/// connection discarded instead.
pub(super) struct HostClientLease {
    client: Option<DaemonClient>,
    pool: Option<HostClientPool>,
    server_id: Option<String>,
    discard: bool,
}

impl HostClientLease {
    fn unpooled(client: DaemonClient) -> Self {
        Self {
            client: Some(client),
            pool: None,
            server_id: None,
            discard: false,
        }
    }

    fn pooled(client: DaemonClient, pool: &HostClientPool, server_id: &str) -> Self {
        Self {
            client: Some(client),
            pool: Some(pool.clone()),
            server_id: Some(server_id.to_owned()),
            discard: false,
        }
    }

    fn connection(&mut self) -> &mut DaemonClient {
        self.client
            .as_mut()
            .expect("host client lease holds a connection")
    }

    /// Marks every use through [`std::ops::DerefMut`] as unfinished until
    /// [`Self::completed`] confirms the last operation returned normally. A future
    /// dropped while awaiting leaves the mark set, so its connection is not pooled.
    pub(super) fn completed(&mut self) {
        self.discard = false;
    }

    pub(super) async fn request(
        &mut self,
        message: SessionInboundMessage,
        request_id: &str,
    ) -> Result<SessionOutboundMessage, ClientError> {
        let previous = self.discard;
        self.discard = true;
        let result = self.connection().request(message, request_id).await;
        self.discard = previous;
        result
    }

    /// [`Self::request`] with its own deadline.
    pub(super) async fn request_with_timeout(
        &mut self,
        message: SessionInboundMessage,
        request_id: &str,
        deadline: Duration,
    ) -> Result<SessionOutboundMessage, ClientError> {
        let previous = self.discard;
        self.discard = true;
        let result = self
            .connection()
            .request_with_timeout(message, request_id, deadline)
            .await;
        self.discard = previous;
        result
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
        self.discard = true;
        self.connection()
    }
}

fn return_to_idle_pool<T>(
    pool: &Mutex<IdlePool<T>>,
    server_id: &str,
    client: T,
    now: time::Instant,
    is_closed: impl Fn(&T) -> bool,
) -> bool {
    if is_closed(&client) {
        return false;
    }
    pool.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .put(
            server_id,
            client,
            now,
            HOST_CLIENT_IDLE_LIMIT,
            MAX_IDLE_HOST_CLIENTS,
            is_closed,
        )
}

/// Returns a dropped lease's connection to the pool only when its last use finished
/// normally and the connection is still open.
fn release_dropped_lease<T>(
    pool: &Mutex<IdlePool<T>>,
    server_id: &str,
    client: T,
    discard: bool,
    now: time::Instant,
    is_closed: impl Fn(&T) -> bool,
) -> bool {
    if discard {
        return false;
    }
    return_to_idle_pool(pool, server_id, client, now, is_closed)
}

impl Drop for HostClientLease {
    fn drop(&mut self) {
        let Some(client) = self.client.take() else {
            return;
        };
        let (Some(pool), Some(server_id)) = (self.pool.take(), self.server_id.take()) else {
            return;
        };
        release_dropped_lease(
            &pool,
            &server_id,
            client,
            self.discard,
            time::Instant::now(),
            DaemonClient::is_closed,
        );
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
    let idle = {
        let mut pool = connector
            .host_clients
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        pool.take(
            server_id,
            time::Instant::now(),
            HOST_CLIENT_IDLE_LIMIT,
            DaemonClient::is_closed,
        )
    };
    if let Some(client) = idle {
        return Ok(HostClientLease::pooled(
            client,
            &connector.host_clients,
            server_id,
        ));
    }
    // Route admission checks the live registration, including during restart retries.
    let client = DaemonClient::connect_routed(
        &connector.endpoint,
        &connector.home,
        connector.timeout,
        &connector.identity.snapshot(),
        server_id,
    )
    .await
    .map_err(|e| connected_host_error(connector.lang.get(), e))?;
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

    struct FakeClient {
        id: u32,
        closed: std::rc::Rc<std::cell::Cell<bool>>,
    }

    fn fake(id: u32) -> FakeClient {
        FakeClient {
            id,
            closed: std::rc::Rc::new(std::cell::Cell::new(false)),
        }
    }

    fn is_closed(client: &FakeClient) -> bool {
        client.closed.get()
    }

    #[test]
    fn idle_connection_is_returned_and_reused() {
        let pool = Mutex::new(IdlePool::<FakeClient>::default());
        let start = time::Instant::now();
        let client = fake(1);
        let handle = client.closed.clone();
        assert!(return_to_idle_pool(&pool, "host", client, start, is_closed));
        let taken = pool
            .lock()
            .unwrap()
            .take(
                "host",
                start + Duration::from_secs(10),
                HOST_CLIENT_IDLE_LIMIT,
                is_closed,
            )
            .expect("idle connection is reused");
        assert_eq!(taken.id, 1);
        assert!(!handle.get());
        assert!(
            pool.lock()
                .unwrap()
                .take(
                    "host",
                    start + Duration::from_secs(10),
                    HOST_CLIENT_IDLE_LIMIT,
                    is_closed
                )
                .is_none()
        );
    }

    #[test]
    fn failed_connection_is_not_returned_to_the_pool() {
        let pool = Mutex::new(IdlePool::<FakeClient>::default());
        let start = time::Instant::now();
        let client = fake(1);
        client.closed.set(true);
        assert!(!return_to_idle_pool(
            &pool, "host", client, start, is_closed
        ));
        assert!(
            pool.lock()
                .unwrap()
                .take("host", start, HOST_CLIENT_IDLE_LIMIT, is_closed)
                .is_none()
        );
    }

    #[test]
    fn a_lease_marked_discard_is_not_returned_to_the_pool() {
        let pool = Mutex::new(IdlePool::<FakeClient>::default());
        let start = time::Instant::now();
        assert!(!release_dropped_lease(
            &pool,
            "host",
            fake(1),
            true,
            start,
            is_closed
        ));
        assert!(
            pool.lock()
                .unwrap()
                .take("host", start, HOST_CLIENT_IDLE_LIMIT, is_closed)
                .is_none()
        );
        assert!(release_dropped_lease(
            &pool,
            "host",
            fake(2),
            false,
            start,
            is_closed
        ));
        assert_eq!(
            pool.lock()
                .unwrap()
                .take("host", start, HOST_CLIENT_IDLE_LIMIT, is_closed)
                .map(|client| client.id),
            Some(2)
        );
    }

    #[test]
    fn closed_idle_connection_is_discarded_on_take() {
        let mut pool = IdlePool::<FakeClient>::default();
        let start = time::Instant::now();
        let client = fake(1);
        let flag = client.closed.clone();
        assert!(pool.put(
            "host",
            client,
            start,
            HOST_CLIENT_IDLE_LIMIT,
            MAX_IDLE_HOST_CLIENTS,
            is_closed
        ));
        flag.set(true);
        assert!(
            pool.take(
                "host",
                start + Duration::from_secs(1),
                HOST_CLIENT_IDLE_LIMIT,
                is_closed
            )
            .is_none()
        );
    }

    #[test]
    fn idle_connection_expires_after_the_idle_limit() {
        let mut pool = IdlePool::<FakeClient>::default();
        let start = time::Instant::now();
        assert!(pool.put(
            "host",
            fake(1),
            start,
            HOST_CLIENT_IDLE_LIMIT,
            MAX_IDLE_HOST_CLIENTS,
            is_closed
        ));
        assert!(
            pool.take(
                "host",
                start + HOST_CLIENT_IDLE_LIMIT,
                HOST_CLIENT_IDLE_LIMIT,
                is_closed
            )
            .is_none()
        );

        assert!(pool.put(
            "host",
            fake(2),
            start,
            HOST_CLIENT_IDLE_LIMIT,
            MAX_IDLE_HOST_CLIENTS,
            is_closed
        ));
        assert_eq!(
            pool.take(
                "host",
                start + HOST_CLIENT_IDLE_LIMIT - Duration::from_secs(1),
                HOST_CLIENT_IDLE_LIMIT,
                is_closed
            )
            .map(|client| client.id),
            Some(2)
        );
    }

    #[test]
    fn expired_or_closed_entries_are_pruned_before_the_cap_applies() {
        let mut pool = IdlePool::<FakeClient>::default();
        let start = time::Instant::now();
        assert!(pool.put(
            "host",
            fake(1),
            start,
            HOST_CLIENT_IDLE_LIMIT,
            MAX_IDLE_HOST_CLIENTS,
            is_closed
        ));
        let second = fake(2);
        let flag = second.closed.clone();
        assert!(pool.put(
            "host",
            second,
            start,
            HOST_CLIENT_IDLE_LIMIT,
            MAX_IDLE_HOST_CLIENTS,
            is_closed
        ));
        flag.set(true);
        assert!(pool.put(
            "host",
            fake(3),
            start + HOST_CLIENT_IDLE_LIMIT,
            HOST_CLIENT_IDLE_LIMIT,
            MAX_IDLE_HOST_CLIENTS,
            is_closed
        ));
        assert_eq!(
            pool.take(
                "host",
                start + HOST_CLIENT_IDLE_LIMIT + Duration::from_secs(1),
                HOST_CLIENT_IDLE_LIMIT,
                is_closed
            )
            .map(|client| client.id),
            Some(3)
        );
    }

    #[test]
    fn idle_pool_keeps_at_most_two_connections_per_host() {
        let pool = Mutex::new(IdlePool::<FakeClient>::default());
        let start = time::Instant::now();
        assert!(return_to_idle_pool(
            &pool,
            "host",
            fake(1),
            start,
            is_closed
        ));
        assert!(return_to_idle_pool(
            &pool,
            "host",
            fake(2),
            start,
            is_closed
        ));
        assert!(!return_to_idle_pool(
            &pool,
            "host",
            fake(3),
            start,
            is_closed
        ));
        assert!(return_to_idle_pool(
            &pool,
            "other",
            fake(4),
            start,
            is_closed
        ));
        let mut state = pool.lock().unwrap();
        let ids = |server_id: &str, state: &mut IdlePool<FakeClient>| {
            let mut ids: Vec<u32> = std::iter::from_fn(|| {
                state
                    .take(server_id, start, HOST_CLIENT_IDLE_LIMIT, is_closed)
                    .map(|client| client.id)
            })
            .collect();
            ids.sort_unstable();
            ids
        };
        assert_eq!(ids("host", &mut state), vec![1, 2]);
        assert_eq!(ids("other", &mut state), vec![4]);
    }

    #[test]
    fn prune_discards_expired_and_closed_connections_across_hosts() {
        let mut pool = IdlePool::<FakeClient>::default();
        let start = time::Instant::now();
        let put = |pool: &mut IdlePool<FakeClient>, host: &str, client: FakeClient, at| {
            assert!(pool.put(
                host,
                client,
                at,
                HOST_CLIENT_IDLE_LIMIT,
                MAX_IDLE_HOST_CLIENTS,
                is_closed
            ));
        };
        put(&mut pool, "host", fake(1), start);
        put(&mut pool, "host", fake(3), start + Duration::from_secs(30));
        let closed = fake(2);
        let closed_flag = closed.closed.clone();
        put(&mut pool, "closed-host", closed, start);
        let closed_fresh = fake(5);
        let closed_fresh_flag = closed_fresh.closed.clone();
        put(
            &mut pool,
            "closed-fresh-host",
            closed_fresh,
            start + Duration::from_secs(50),
        );
        put(
            &mut pool,
            "fresh-host",
            fake(4),
            start + Duration::from_secs(30),
        );
        closed_flag.set(true);
        closed_fresh_flag.set(true);

        let now = start + Duration::from_secs(61);
        let mut removed: Vec<u32> = pool
            .prune(now, HOST_CLIENT_IDLE_LIMIT, is_closed)
            .into_iter()
            .map(|client| client.id)
            .collect();
        removed.sort_unstable();
        assert_eq!(removed, vec![1, 2, 5]);

        assert!(!pool.idle.contains_key("closed-host"));
        assert!(!pool.idle.contains_key("closed-fresh-host"));
        assert!(pool.idle.contains_key("host"));
        assert!(pool.idle.contains_key("fresh-host"));
        let kept: Vec<u32> = pool.idle["host"]
            .iter()
            .map(|entry| entry.client.id)
            .collect();
        assert_eq!(kept, vec![3]);
        assert_eq!(
            pool.take("fresh-host", now, HOST_CLIENT_IDLE_LIMIT, is_closed)
                .map(|client| client.id),
            Some(4)
        );
    }

    #[test]
    fn prune_keeps_unexpired_connections_intact() {
        let mut pool = IdlePool::<FakeClient>::default();
        let start = time::Instant::now();
        assert!(pool.put(
            "host",
            fake(1),
            start,
            HOST_CLIENT_IDLE_LIMIT,
            MAX_IDLE_HOST_CLIENTS,
            is_closed
        ));
        assert!(
            pool.prune(
                start + Duration::from_secs(10),
                HOST_CLIENT_IDLE_LIMIT,
                is_closed
            )
            .is_empty()
        );
        assert_eq!(
            pool.take(
                "host",
                start + Duration::from_secs(10),
                HOST_CLIENT_IDLE_LIMIT,
                is_closed
            )
            .map(|client| client.id),
            Some(1)
        );
    }
}
