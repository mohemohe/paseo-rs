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
        machine_kind: info.machine_kind.as_value().cloned(),
        features: info
            .features
            .iter()
            .flatten()
            .filter(|(_, value)| value.as_bool() == Some(true))
            .map(|(name, _)| name.clone())
            .collect(),
        current_account: info.extra.get("currentAccount").and_then(|account| {
            Some(paseo_protocol::UserMessageAuthor {
                account_id: account["id"].as_str()?.to_owned(),
                label: account["label"].as_str()?.to_owned(),
                avatar_revision: match account["avatarRevision"].as_str() {
                    Some(revision) => paseo_protocol::OptionalNullable::Value(revision.to_owned()),
                    None => paseo_protocol::OptionalNullable::Null,
                },
            })
        }),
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

enum PoolEntry<C> {
    /// An open shared connection ready to hand out handles.
    Connected {
        connection: C,
        last_used: time::Instant,
    },
    /// A connection attempt in progress; later callers wait on its result
    /// instead of opening another route.
    Connecting {
        result: tokio::sync::watch::Receiver<Option<Result<C, String>>>,
    },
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
        .filter(|(_, entry)| match entry {
            PoolEntry::Connected {
                connection,
                last_used,
            } => {
                connection.is_closed()
                    || (connection.handle_count() == 0
                        && now.duration_since(*last_used) >= HOST_CLIENT_IDLE_LIMIT)
            }
            PoolEntry::Connecting { .. } => false,
        })
        .map(|(server_id, _)| server_id.clone())
        .collect();
    expired
        .into_iter()
        .filter_map(|server_id| match entries.remove(&server_id) {
            Some(PoolEntry::Connected { connection, .. }) => Some(connection),
            _ => None,
        })
        .collect()
}

enum AcquireStep<C: PooledConnection> {
    Client(C::Client),
    Wait(tokio::sync::watch::Receiver<Option<Result<C, String>>>),
    Lead {
        wait: tokio::sync::watch::Receiver<Option<Result<C, String>>>,
        tx: tokio::sync::watch::Sender<Option<Result<C, String>>>,
        stale: Option<PoolEntry<C>>,
    },
}

/// Takes an open shared connection for `server_id` or connects a new one. Entries
/// that closed while idle are removed and replaced. While a connection attempt is
/// in progress, later callers wait for its result instead of opening another route.
/// The attempt runs in its own task so a cancelled leader does not strand waiters.
async fn acquire<C, Fut>(
    entries: &Arc<Mutex<HashMap<String, PoolEntry<C>>>>,
    server_id: &str,
    connect: Fut,
) -> Result<C::Client, String>
where
    C: PooledConnection + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<C, String>> + Send + 'static,
{
    let step = {
        let mut map = entries
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        match map.get(server_id) {
            Some(PoolEntry::Connected { connection, .. }) if !connection.is_closed() => {
                AcquireStep::Client(connection.open_client())
            }
            Some(PoolEntry::Connecting { result }) => AcquireStep::Wait(result.clone()),
            _ => {
                let stale = map.remove(server_id);
                let (tx, rx) = tokio::sync::watch::channel(None);
                map.insert(
                    server_id.to_owned(),
                    PoolEntry::Connecting { result: rx.clone() },
                );
                AcquireStep::Lead {
                    wait: rx,
                    tx,
                    stale,
                }
            }
        }
    };
    match step {
        AcquireStep::Client(client) => Ok(client),
        AcquireStep::Wait(mut wait) => wait_for_connection(&mut wait).await,
        AcquireStep::Lead {
            mut wait,
            tx,
            stale,
        } => {
            drop(stale);
            spawn_connection(Arc::clone(entries), server_id.to_owned(), connect, tx);
            wait_for_connection(&mut wait).await
        }
    }
}

async fn wait_for_connection<C: PooledConnection>(
    wait: &mut tokio::sync::watch::Receiver<Option<Result<C, String>>>,
) -> Result<C::Client, String> {
    loop {
        if let Some(result) = wait.borrow_and_update().clone() {
            return match result {
                Ok(connection) => Ok(connection.open_client()),
                Err(error) => Err(error),
            };
        }
        if wait.changed().await.is_err() {
            return Err("ホストへの接続が中断されました".to_owned());
        }
    }
}

fn spawn_connection<C, Fut>(
    entries: Arc<Mutex<HashMap<String, PoolEntry<C>>>>,
    server_id: String,
    connect: Fut,
    tx: tokio::sync::watch::Sender<Option<Result<C, String>>>,
) where
    C: PooledConnection + Send + Sync + 'static,
    Fut: std::future::Future<Output = Result<C, String>> + Send + 'static,
{
    tokio::spawn(async move {
        let outcome = connect.await;
        let published = outcome.clone();
        {
            let mut map = entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            match &outcome {
                Ok(connection) => {
                    map.insert(
                        server_id.clone(),
                        PoolEntry::Connected {
                            connection: connection.clone(),
                            last_used: time::Instant::now(),
                        },
                    );
                }
                Err(_) => {
                    if matches!(map.get(&server_id), Some(PoolEntry::Connecting { .. })) {
                        map.remove(&server_id);
                    }
                }
            }
        }
        let _ = tx.send(Some(published));
    });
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

    /// Has the next use connect anew, which reads what the host says about itself again.
    pub(super) fn retire(&mut self) {
        if let (Some(pool), Some(server_id)) = (&self.pool, &self.server_id) {
            pool.entries
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(server_id);
        }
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
        if let Some(PoolEntry::Connected { last_used, .. }) = entries.get_mut(&server_id) {
            *last_used = time::Instant::now();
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
    let endpoint = connector.endpoint.clone();
    let home = connector.home.clone();
    let timeout = connector.timeout;
    let identity = connector.identity.snapshot();
    let lang = connector.lang.get();
    let target = server_id.to_owned();
    let client = acquire(&connector.host_clients.entries, server_id, async move {
        let client = DaemonClient::connect_routed(&endpoint, &home, timeout, &identity, &target)
            .await
            .map_err(|e| connected_host_error(lang, e))?;
        client
            .into_shared()
            .map_err(|e| connected_host_error(lang, e))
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
) -> Result<DaemonGetStatusResponsePayload, String> {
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
                return Ok(worker);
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
        let worker = wait_for_replacement(
            connector,
            server_id,
            WorkerInstance::from_status(&previous),
            None,
        )
        .await?;
        if kill_terminals {
            confirm_terminals_closed(connector.lang.get(), &worker)?;
        }
    }
    Ok(())
}

/// The rest of a restart that closed the terminals of the host the window is connected to.
pub(super) async fn confirm_restart(
    connector: &ComposerConnector,
    server_id: &str,
) -> Result<(), String> {
    let mut client = host_client(connector, server_id).await?;
    let worker = status(&connector.lang, &mut client).await?;
    client.completed();
    confirm_terminals_closed(connector.lang.get(), &worker)
}

/// Upstream `restartDaemonFromSettings`: the replacement also reports every terminal process
/// that may still run.
fn confirm_terminals_closed(
    lang: Lang,
    worker: &DaemonGetStatusResponsePayload,
) -> Result<(), String> {
    let left: Vec<String> = worker
        .terminal_cleanup_unconfirmed
        .as_ref()
        .and_then(serde_json::Value::as_array)
        .into_iter()
        .flatten()
        .map(|entry| {
            format!(
                "pid {} ({}): {}",
                entry["pid"],
                entry["role"].as_str().unwrap_or_default(),
                entry["detail"].as_str().unwrap_or_default(),
            )
        })
        .collect();
    if left.is_empty() {
        return Ok(());
    }
    Err(trf(
        lang,
        "デーモンは再起動しましたが、ターミナルが終了したことを確認できませんでした。まだ動いている可能性があります: {0}",
        &[&left.join(", ")],
    ))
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
    fn a_restart_names_the_terminals_that_may_still_run() {
        let worker = |left: serde_json::Value| {
            serde_json::from_value::<DaemonGetStatusResponsePayload>(serde_json::json!({
                "requestId": "r", "serverId": "s", "pid": 1, "nodePath": "", "listen": null,
                "providers": [], "terminalCleanupUnconfirmed": left,
            }))
            .unwrap()
        };
        let empty = worker(serde_json::json!([]));
        assert_eq!(confirm_terminals_closed(Lang::En, &empty), Ok(()));
        let left = worker(serde_json::json!([
            {"pid": 42, "role": "terminal", "reason": "still running", "detail": "hung"}
        ]));
        let error = confirm_terminals_closed(Lang::En, &left).unwrap_err();
        assert!(error.ends_with("pid 42 (terminal): hung"), "{error}");
    }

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

    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    #[derive(Clone)]
    struct FakeConnection {
        id: u32,
        closed: Arc<AtomicBool>,
        handles: Arc<AtomicUsize>,
    }

    impl FakeConnection {
        fn new(id: u32, closed: bool) -> Self {
            Self {
                id,
                closed: Arc::new(AtomicBool::new(closed)),
                handles: Arc::new(AtomicUsize::new(0)),
            }
        }
    }

    impl PooledConnection for FakeConnection {
        type Client = u32;

        fn is_closed(&self) -> bool {
            self.closed.load(Ordering::SeqCst)
        }

        fn handle_count(&self) -> usize {
            self.handles.load(Ordering::SeqCst)
        }

        fn open_client(&self) -> u32 {
            self.handles.fetch_add(1, Ordering::SeqCst);
            self.id
        }
    }

    #[tokio::test]
    async fn closed_pooled_connection_is_replaced_and_open_one_reused() {
        let start = time::Instant::now();
        let entries = Arc::new(Mutex::new(HashMap::from([(
            "host".to_owned(),
            PoolEntry::Connected {
                connection: FakeConnection::new(1, true),
                last_used: start,
            },
        )])));
        let created = Arc::new(AtomicUsize::new(0));
        let first_count = created.clone();
        let client = acquire(&entries, "host", async move {
            first_count.fetch_add(1, Ordering::SeqCst);
            Ok(FakeConnection::new(2, false))
        })
        .await
        .expect("acquire replaces closed connection");
        assert_eq!(client, 2);
        assert_eq!(created.load(Ordering::SeqCst), 1);
        match &entries.lock().unwrap()["host"] {
            PoolEntry::Connected { connection, .. } => assert_eq!(connection.id, 2),
            PoolEntry::Connecting { .. } => panic!("expected a connected entry"),
        }

        let second_count = created.clone();
        let reused = acquire(&entries, "host", async move {
            second_count.fetch_add(1, Ordering::SeqCst);
            Ok(FakeConnection::new(3, false))
        })
        .await
        .expect("acquire reuses open connection");
        assert_eq!(reused, 2);
        assert_eq!(created.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn concurrent_acquires_share_one_connection_attempt() {
        let entries = Arc::new(Mutex::new(HashMap::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let connect = |calls: Arc<AtomicUsize>, gate: Arc<tokio::sync::Semaphore>| async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let _permit = gate.acquire().await.unwrap();
            Ok(FakeConnection::new(7, false))
        };
        let releaser = tokio::spawn({
            let calls = calls.clone();
            let gate = gate.clone();
            async move {
                while calls.load(Ordering::SeqCst) == 0 {
                    tokio::task::yield_now().await;
                }
                gate.add_permits(1);
            }
        });
        let (first, second, third) = tokio::join!(
            acquire(&entries, "host", connect(calls.clone(), gate.clone()),),
            acquire(&entries, "host", connect(calls.clone(), gate.clone()),),
            acquire(&entries, "host", connect(calls.clone(), gate.clone()),),
        );
        releaser.await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(first.unwrap(), 7);
        assert_eq!(second.unwrap(), 7);
        assert_eq!(third.unwrap(), 7);
        let handles = match &entries.lock().unwrap()["host"] {
            PoolEntry::Connected { connection, .. } => connection.handles.load(Ordering::SeqCst),
            PoolEntry::Connecting { .. } => panic!("connection attempt should have completed"),
        };
        assert_eq!(handles, 3);
    }

    #[tokio::test]
    async fn concurrent_acquires_share_connection_failure() {
        let entries = Arc::new(Mutex::new(HashMap::new()));
        let calls = Arc::new(AtomicUsize::new(0));
        let gate = Arc::new(tokio::sync::Semaphore::new(0));
        let connect = |calls: Arc<AtomicUsize>, gate: Arc<tokio::sync::Semaphore>| async move {
            calls.fetch_add(1, Ordering::SeqCst);
            let _permit = gate.acquire().await.unwrap();
            Err::<FakeConnection, String>("connection refused".to_owned())
        };
        let releaser = tokio::spawn({
            let calls = calls.clone();
            let gate = gate.clone();
            async move {
                while calls.load(Ordering::SeqCst) == 0 {
                    tokio::task::yield_now().await;
                }
                gate.add_permits(1);
            }
        });
        let (first, second, third) = tokio::join!(
            acquire(&entries, "host", connect(calls.clone(), gate.clone()),),
            acquire(&entries, "host", connect(calls.clone(), gate.clone()),),
            acquire(&entries, "host", connect(calls.clone(), gate.clone()),),
        );
        releaser.await.unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        assert_eq!(first.unwrap_err(), "connection refused");
        assert_eq!(second.unwrap_err(), "connection refused");
        assert_eq!(third.unwrap_err(), "connection refused");
        assert!(entries.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn prune_discards_closed_and_idle_connections_without_handles() {
        let start = time::Instant::now();
        let mut entries = HashMap::from([
            (
                "closed".to_owned(),
                PoolEntry::Connected {
                    connection: FakeConnection::new(1, true),
                    last_used: start + Duration::from_secs(30),
                },
            ),
            (
                "idle".to_owned(),
                PoolEntry::Connected {
                    connection: FakeConnection::new(2, false),
                    last_used: start,
                },
            ),
            (
                "fresh".to_owned(),
                PoolEntry::Connected {
                    connection: FakeConnection::new(3, false),
                    last_used: start + Duration::from_secs(30),
                },
            ),
            (
                "active".to_owned(),
                PoolEntry::Connected {
                    connection: FakeConnection::new(4, false),
                    last_used: start,
                },
            ),
        ]);
        if let PoolEntry::Connected { connection, .. } = &entries["active"] {
            connection.handles.store(1, Ordering::SeqCst);
        }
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
