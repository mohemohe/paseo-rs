mod client;
pub(crate) mod link;
mod route;
mod session;
mod target;
mod virtual_socket;

pub(crate) use client::HostClient;
pub(crate) use session::HostSession;

use crate::router::SessionContext;
use link::LiveLink;
use paseo_protocol::*;
use serde::{Deserialize, Serialize};
use std::{
    collections::HashMap,
    path::{Path, PathBuf},
    sync::Arc,
};
use tokio::{
    sync::{Mutex, broadcast},
    task::JoinHandle,
};
use uuid::Uuid;

type Error = HostErrorInfo;
fn error(code: &str, message: impl Into<String>) -> Error {
    Error {
        code: code.into(),
        message: message.into(),
    }
}
fn unexpected() -> Error {
    error(
        "host_error",
        "Host operation failed. Check the connection and retry.",
    )
}

#[derive(Clone, Serialize, Deserialize)]
struct Saved {
    #[serde(flatten)]
    host: ConnectedHost,
    connection: String,
}

impl Saved {
    fn reset(&mut self) {
        self.host.status = if self.host.enabled {
            HostStatus::Connecting
        } else {
            HostStatus::Disabled
        };
        self.host.next_retry_at.0 = None;
    }
}

#[derive(Default)]
struct State {
    rows: Vec<Saved>,
    tasks: HashMap<String, JoinHandle<()>>,
    live: HashMap<String, Arc<LiveLink>>,
    stopping: bool,
}

impl State {
    fn index(&self, id: &str) -> Result<usize, Error> {
        self.rows
            .iter()
            .position(|r| r.host.registration_id == id)
            .ok_or_else(|| error("host_unknown", "Unknown host registration"))
    }
    fn summary(&self, row: &Saved) -> ConnectedHost {
        let mut host = row.host.clone();
        if let Some(link) = self.live.get(&host.registration_id) {
            host.version = link
                .version
                .clone()
                .map_or(OptionalNullable::Null, OptionalNullable::Value);
            host.permissions = link.permissions.clone();
            host.connected_at = host
                .last_online_at
                .0
                .clone()
                .map_or(OptionalNullable::Null, OptionalNullable::Value);
        }
        host
    }
    fn stop(&mut self, id: &str, code: &str) {
        if let Some(link) = self.live.remove(id) {
            link.close(error(code, "Host access was disabled, replaced or removed"));
        }
        if let Some(task) = self.tasks.remove(id) {
            task.abort();
        }
    }
}

pub(crate) struct ConnectedHostsService {
    identity: HostDirectorySelf,
    route_slots: Arc<tokio::sync::Semaphore>,
    tls_config: Option<Arc<rustls::ClientConfig>>,
    ssh_program: PathBuf,
    liveness: link::LivenessTiming,
    version: Option<String>,
    path: PathBuf,
    load_failed: bool,
    state: Mutex<State>,
    changes: broadcast::Sender<Arc<HostDirectory>>,
}

fn load(path: &Path) -> Result<Vec<Saved>, ()> {
    let data = match std::fs::read(path) {
        Ok(data) => data,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(_) => return Err(()),
    };
    let mut rows: Vec<Saved> = serde_json::from_slice(&data).map_err(|_| ())?;
    for row in &mut rows {
        row.reset();
        row.host.version = OptionalNullable::Missing;
        row.host.permissions = None;
        row.host.connected_at = OptionalNullable::Missing;
    }
    Ok(rows)
}

fn connection_target(connection: &str) -> Result<target::Target, Error> {
    let target = target::parse(connection)?;
    #[cfg(not(windows))]
    if target.pipe {
        return Err(link::pipe_unsupported());
    }
    Ok(target)
}

impl ConnectedHostsService {
    // DaemonServices is constructed on the startup blocking worker.
    pub(crate) fn new(
        home: &Path,
        info: &ServerInfoStatusPayload,
        tls_config: Option<Arc<rustls::ClientConfig>>,
        ssh_program: PathBuf,
    ) -> Arc<Self> {
        let path = home.join("hosts.json");
        let rows = load(&path);
        if rows.is_err() {
            tracing::warn!("Cannot read saved connected hosts");
        }
        Arc::new(Self {
            identity: HostDirectorySelf {
                server_id: info.server_id.as_str().into(),
                label: info
                    .hostname
                    .clone()
                    .unwrap_or_else(|| info.server_id.as_str().into()),
            },
            route_slots: Arc::new(tokio::sync::Semaphore::new(128)),
            tls_config,
            ssh_program,
            liveness: link::liveness_timing(home),
            version: info.version.clone(),
            path,
            load_failed: rows.is_err(),
            state: Mutex::new(State {
                rows: rows.unwrap_or_default(),
                ..Default::default()
            }),
            changes: broadcast::channel(128).0,
        })
    }

    // Wait for startup recovery and the home lock before spawning long-lived links.
    pub(crate) async fn connect_saved(self: &Arc<Self>) {
        let mut state = self.state.lock().await;
        for index in 0..state.rows.len() {
            self.start(&mut state, index);
        }
    }

    pub(crate) async fn shutdown(&self) {
        let mut state = self.state.lock().await;
        state.stopping = true;
        for id in state.tasks.keys().cloned().collect::<Vec<_>>() {
            state.stop(&id, "host_offline");
        }
    }

    fn start(self: &Arc<Self>, state: &mut State, index: usize) {
        let row = &state.rows[index];
        if row.host.enabled {
            let id = row.host.registration_id.clone();
            let task = tokio::spawn(self.clone().run(id.clone(), row.connection.clone()));
            state.tasks.insert(id, task);
        }
    }

    async fn writable(&self) -> Result<tokio::sync::MutexGuard<'_, State>, Error> {
        if self.load_failed {
            return Err(unexpected());
        }
        let state = self.state.lock().await;
        if state.stopping {
            return Err(error("host_offline", "Daemon is stopping"));
        }
        Ok(state)
    }

    // Serialize disk commits with link acceptance and publish only committed rows.
    async fn commit(&self, state: &mut State, rows: Vec<Saved>) -> Result<(), Error> {
        let path = self.path.clone();
        state.rows = tokio::task::spawn_blocking(move || {
            let data = serde_json::to_vec(&rows).map_err(|_| unexpected())?;
            paseo_core::write_private_file_atomic(&path, data).map_err(|_| unexpected())?;
            Ok::<_, Error>(rows)
        })
        .await
        .map_err(|_| unexpected())??;
        Ok(())
    }

    fn directory(&self, state: &State) -> HostDirectory {
        HostDirectory {
            self_host: self.identity.clone(),
            hosts: state.rows.iter().map(|r| state.summary(r)).collect(),
        }
    }
    fn changed(&self, state: &State) {
        if self.changes.receiver_count() > 0 {
            let _ = self.changes.send(Arc::new(self.directory(state)));
        }
    }

    pub(crate) async fn lookup(&self, id: &str) -> Result<(ConnectedHost, Arc<LiveLink>), Error> {
        let state = self.state.lock().await;
        let row = state
            .rows
            .iter()
            .find(|r| r.host.server_id.0.as_deref() == Some(id))
            .ok_or_else(|| error("host_unknown", format!("Unknown host {id}")))?;
        if !row.host.enabled {
            return Err(error(
                "host_disabled",
                format!("Enable host {id} before using it"),
            ));
        }
        if row.host.status != HostStatus::Online {
            return Err(row
                .host
                .error
                .0
                .clone()
                .unwrap_or_else(|| error("host_offline", format!("Host {id} is offline"))));
        }
        let link = state
            .live
            .get(&row.host.registration_id)
            .ok_or_else(|| error("host_offline", "Host is offline"))?;
        Ok((state.summary(row), link.clone()))
    }

    pub(crate) async fn list(self: &Arc<Self>, ctx: &SessionContext, p: HostsListRequestPayload) {
        if self.load_failed {
            return fail(ctx, p.request_id, "hosts.list.request", unexpected()).await;
        }
        let mut subscription_id = None;
        let mut start_observer = None;
        let mut displaced = Vec::new();
        let state = self.state.lock().await;
        if p.observe == Some(true) {
            let ids = match ctx.begin_subscription(&p.request_id, None) {
                Ok(ids) => ids,
                Err(message) => {
                    drop(state);
                    return fail(
                        ctx,
                        p.request_id,
                        "hosts.list.request",
                        error("invalid_message", message),
                    )
                    .await;
                }
            };
            let mut changes = self.changes.subscribe();
            let mut disconnect = ctx.disconnect_watch();
            let outbound = ctx.subscription_outbound(&ids.id);
            let id = ids.response_id.clone();
            subscription_id = Some(id.clone());
            let service = Arc::downgrade(self);
            // Buffer updates until the initial snapshot is in the session queue.
            let (start, ready) = tokio::sync::oneshot::channel();
            start_observer = Some(start);
            let task = tokio::spawn(async move {
                if ready.await.is_err() {
                    return;
                }
                loop {
                    let next = tokio::select! {
                        _ = disconnect.wait_for(|closed| *closed) => break,
                        next = changes.recv() => next,
                    };
                    let directory = match next {
                        Ok(snapshot) => (*snapshot).clone(),
                        Err(broadcast::error::RecvError::Closed) => break,
                        Err(broadcast::error::RecvError::Lagged(_)) => {
                            let Some(service) = service.upgrade() else {
                                break;
                            };
                            let state = service.state.lock().await;
                            changes = service.changes.subscribe();
                            service.directory(&state)
                        }
                    };
                    if !outbound
                        .send_session(SessionOutboundMessage::HostsChanged {
                            payload: Box::new(HostsChangedPayload {
                                subscription_id: id.clone(),
                                directory,
                            }),
                        })
                        .await
                    {
                        break;
                    }
                }
            });
            displaced = ctx.register_subscription(
                "hosts",
                ids,
                Box::new(move || {
                    Box::pin(async move {
                        task.abort();
                    })
                }),
            );
        }
        let directory = self.directory(&state);
        drop(state);
        for release in displaced {
            release().await;
        }
        let sent = ctx
            .send_session(SessionOutboundMessage::HostsListResponse {
                payload: Box::new(HostsListResponsePayload {
                    request_id: p.request_id,
                    directory,
                    subscription_id,
                }),
            })
            .await;
        if let (true, Some(start)) = (sent, start_observer) {
            let _ = start.send(());
        }
    }

    pub(crate) async fn add(self: &Arc<Self>, ctx: &SessionContext, p: HostsAddRequestPayload) {
        match self.insert(ctx.hosts.source(), p.input).await {
            Ok(host) => {
                ctx.send_session(SessionOutboundMessage::HostsAddResponse {
                    payload: Box::new(HostsAddResponsePayload {
                        request_id: p.request_id,
                        host,
                    }),
                })
                .await;
            }
            Err(e) => fail(ctx, p.request_id, "hosts.add.request", e).await,
        }
    }

    async fn insert(
        self: &Arc<Self>,
        source_id: &str,
        input: HostsAddInput,
    ) -> Result<ConnectedHost, Error> {
        let mut state = self.writable().await?;
        let target = connection_target(&input.connection)?;
        let source = HostSource {
            id: source_id.to_owned(),
            key: input
                .source_key
                .unwrap_or_else(|| Uuid::new_v4().to_string()),
        };
        let metadata = input.metadata.unwrap_or_default();
        if let Some(row) = state.rows.iter().find(|r| r.host.source == source) {
            if row.connection == input.connection
                && row.host.label.0 == input.label
                && row.host.metadata == metadata
            {
                return Ok(state.summary(row));
            }
            return Err(error(
                "source_conflict",
                "This source key already exists. Update its registration explicitly.",
            ));
        }
        let index = state.rows.len();
        if index >= 128 {
            return Err(error(
                "resource_limit",
                "Remove a host before adding another (limit 128)",
            ));
        }
        let host = ConnectedHost {
            registration_id: format!("hst_{}", Uuid::new_v4()),
            source,
            metadata,
            server_id: RequiredNullable(None),
            label: RequiredNullable(input.label),
            enabled: true,
            status: HostStatus::Connecting,
            target_description: target.origin,
            last_online_at: RequiredNullable(None),
            next_retry_at: RequiredNullable(None),
            error: RequiredNullable(None),
            version: OptionalNullable::Missing,
            permissions: None,
            connected_at: OptionalNullable::Missing,
        };
        let mut rows = state.rows.clone();
        rows.push(Saved {
            host: host.clone(),
            connection: input.connection,
        });
        self.commit(&mut state, rows).await?;
        self.start(&mut state, index);
        self.changed(&state);
        Ok(host)
    }

    fn manages(&self, ctx: &SessionContext, row: &Saved) -> bool {
        row.host.source.id == ctx.hosts.source()
            || ctx.has_any_permission(&[DaemonPermission::AccessManage])
    }

    pub(crate) async fn update(
        self: &Arc<Self>,
        ctx: &SessionContext,
        p: HostsUpdateRequestPayload,
    ) {
        match self.patch(ctx, &p.registration_id, p.patch).await {
            Ok(host) => {
                ctx.send_session(SessionOutboundMessage::HostsUpdateResponse {
                    payload: Box::new(HostsUpdateResponsePayload {
                        request_id: p.request_id,
                        host,
                    }),
                })
                .await;
            }
            Err(e) => fail(ctx, p.request_id, "hosts.update.request", e).await,
        }
    }

    async fn patch(
        self: &Arc<Self>,
        ctx: &SessionContext,
        id: &str,
        p: HostsUpdatePatch,
    ) -> Result<ConnectedHost, Error> {
        let mut state = self.writable().await?;
        let index = state.index(id)?;
        let mut rows = state.rows.clone();
        let row = &mut rows[index];
        let replace = p.replace_identity == Some(true);
        let restart = p.connection.is_some() || p.enabled.is_some() || replace;
        if (p.connection.is_some() || p.metadata.is_some() || replace) && !self.manages(ctx, row) {
            return Err(error(
                "permission_denied",
                "Only the source or access manager can replace its connection and metadata",
            ));
        }
        if replace && p.connection.is_none() {
            return Err(error(
                "invalid_connection",
                "Identity replacement requires a replacement connection",
            ));
        }
        if let Some(connection) = p.connection {
            let target = connection_target(&connection)?;
            row.host.target_description = target.origin;
            row.connection = connection;
        }
        if replace {
            row.host.server_id.0 = None;
        }
        if let Some(enabled) = p.enabled {
            row.host.enabled = enabled;
        }
        if let Some(metadata) = p.metadata {
            row.host.metadata = metadata;
        }
        match p.label {
            OptionalNullable::Missing => (),
            OptionalNullable::Null => row.host.label.0 = None,
            OptionalNullable::Value(label) => row.host.label.0 = Some(label),
        }
        if restart {
            row.reset();
            row.host.error.0 = None;
        }
        let enabled = row.host.enabled;
        self.commit(&mut state, rows).await?;
        if restart {
            state.stop(
                id,
                if enabled {
                    "host_offline"
                } else {
                    "host_disabled"
                },
            );
            self.start(&mut state, index);
        }
        self.changed(&state);
        Ok(state.summary(&state.rows[index]))
    }

    pub(crate) async fn remove(&self, ctx: &SessionContext, p: HostsRemoveRequestPayload) {
        let result=async{
            let mut state=self.writable().await?;
            let index=state.index(&p.registration_id)?;
            if !self.manages(ctx,&state.rows[index]){return Err(error("permission_denied","Only the source or access manager can remove this host. Disable it to stop access."))}
            let mut rows=state.rows.clone();
            rows.remove(index);
            self.commit(&mut state,rows).await?;
            state.stop(&p.registration_id,"host_unknown");
            self.changed(&state);
            Ok(())
        }.await;
        match result {
            Ok(()) => {
                ctx.send_session(SessionOutboundMessage::HostsRemoveResponse {
                    payload: Box::new(HostsRemoveResponsePayload {
                        request_id: p.request_id,
                    }),
                })
                .await;
            }
            Err(e) => fail(ctx, p.request_id, "hosts.remove.request", e).await,
        }
    }
}

async fn fail(ctx: &SessionContext, id: String, kind: &str, e: Error) {
    ctx.send_rpc_error(id, Some(kind.into()), e.message, Some(e.code))
        .await;
}
