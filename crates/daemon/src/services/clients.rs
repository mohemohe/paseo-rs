use super::access::{Access, session::Principal};
use super::password::AuthMethod;
use super::plugin::{Limits, caller::Caller};
use crate::router::{SessionContext, iso8601_utc_now};
use paseo_protocol::{
    ClientHeartbeatPayload, ClientType, DaemonClientsChangedPayload, DaemonClientsListRequest,
    DaemonClientsListResponsePayload, DaemonPermission, DaemonSessionIpSource,
    DaemonSessionSummary, DaemonSessionTransport, HelloClientInfo, OptionalNullable,
    RequiredNullable, SessionOutboundMessage, SessionScope,
};
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::Duration,
};
use tokio::{
    sync::watch,
    time::{Instant, sleep, sleep_until},
};

/// Where a connection comes from.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Peer {
    #[default]
    LocalIpc,
    Relay,
    /// The Hub of this daemon.
    Hub,
    Ip(IpAddr),
}

pub(crate) struct Identity {
    pub client_id: String,
    pub via_session_id: Option<String>,
    pub host_link: bool,
    pub client_type: ClientType,
    pub client_info: Option<Box<HelloClientInfo>>,
    pub app_version: Option<String>,
    pub peer: Peer,
    pub user_agent: Option<String>,
    pub permissions: Vec<DaemonPermission>,
    pub limits: Limits,
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub(crate) struct Key {
    password_exempt: bool,
    client_id: String,
    account_id: String,
    /// Two devices of an account may name the same client. Only one that proved the key shares
    /// the session, so ending the sessions of a device reaches exactly its connections.
    device: Option<String>,
}

impl Key {
    pub(crate) fn new(method: AuthMethod, client_id: &str, principal: &Principal) -> Self {
        let device = principal.device.as_ref();
        Self {
            password_exempt: matches!(
                method,
                AuthMethod::LocalCredential | AuthMethod::Plugin | AuthMethod::Hub
            ),
            client_id: client_id.to_owned(),
            account_id: principal.account_id.clone(),
            device: device.map(|device| device.public_key_b64.clone()),
        }
    }

    /// The key of an admitted connection.
    pub(super) fn of(ctx: &SessionContext) -> Self {
        let client_id = ctx.known_client_id().unwrap_or_default();
        Self::new(ctx.auth_method(), client_id, &ctx.principal())
    }

    pub(super) fn account_id(&self) -> &str {
        &self.account_id
    }

    pub(super) fn device(&self) -> Option<&str> {
        self.device.as_deref()
    }

    pub(super) fn is_password_exempt(&self) -> bool {
        self.password_exempt
    }
}

/// A session, or a connection that has none yet.
pub(crate) struct Held<'a> {
    pub(super) key: &'a Key,
    pub(super) method: AuthMethod,
    /// Whether any of it goes over the relay.
    pub(super) relay: bool,
    pub(super) session: Option<&'a DaemonSessionSummary>,
}

struct SocketIdentity {
    peer: Peer,
    user_agent: Option<String>,
    via_session_id: Option<String>,
    host_link: bool,
}

struct Session {
    summary: DaemonSessionSummary,
    method: AuthMethod,
    client_info: Option<Box<HelloClientInfo>>,
    // Attach order can differ from connection ID order (hello arrives later).
    sockets: Vec<(u64, Arc<SocketIdentity>)>,
    last_identity: Arc<SocketIdentity>,
    heartbeat: Option<ClientHeartbeatPayload>,
    expiry: Option<Instant>,
    caller: Caller,
    /// Every connection of the session follows them.
    limits: watch::Sender<Limits>,
}

impl Session {
    fn uses_relay(&self) -> bool {
        let sockets = self.sockets.iter().map(|(_, socket)| socket);
        let mut known = sockets.chain([&self.last_identity]);
        known.any(|socket| socket.peer == Peer::Relay)
    }

    /// Why nobody can resume the session anymore.
    fn ended(&self) -> Option<&'static str> {
        let deadline = self.expiry?;
        if self.limits.borrow().expired() {
            Some("evicted")
        } else {
            (deadline <= Instant::now()).then_some("disconnect")
        }
    }
}

pub(crate) struct Registry {
    sessions: Mutex<HashMap<Key, Session>>,
    retention: Mutex<Duration>,
    changes: watch::Sender<()>,
    /// Finds the plugins to tell about closed sessions.
    home: OnceLock<PathBuf>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            sessions: Mutex::default(),
            retention: Mutex::new(Duration::from_secs(90)),
            changes: watch::channel(()).0,
            home: OnceLock::new(),
        }
    }
}

pub(crate) struct Attachment {
    registry: Arc<Registry>,
    key: Key,
    id: u64,
}

impl Drop for Attachment {
    fn drop(&mut self) {
        let mut sessions = self.registry.sessions.lock().expect("client registry");
        // Eviction can remove the session or let a replacement reuse its key.
        let Some(session) = sessions.get_mut(&self.key) else {
            return;
        };
        let Some(index) = session.sockets.iter().position(|(id, _)| *id == self.id) else {
            return;
        };
        session.sockets.remove(index);
        self.registry.changes.send_replace(());
        if !session.sockets.is_empty() {
            return;
        }
        // A virtual socket belongs to one route. It cannot reconnect independently.
        if session.summary.via_session_id.is_some() {
            let closed = sessions.remove(&self.key);
            self.registry.closed(closed, "disconnect");
            return;
        }
        let mut deadline = Instant::now() + *self.registry.retention.lock().expect("retention");
        if let Some(limit) = session.limits.borrow().deadline() {
            deadline = deadline.min(limit);
        }
        session.expiry = Some(deadline);
        let registry = Arc::downgrade(&self.registry);
        let key = self.key.clone();
        tokio::spawn(async move {
            sleep_until(deadline).await;
            let Some(registry) = registry.upgrade() else {
                return;
            };
            let mut sessions = registry.sessions.lock().expect("client registry");
            // A newer disconnect owns its own deadline, even if it also has zero sockets.
            if let Some(session) = sessions.get(&key)
                && session.expiry == Some(deadline)
            {
                let reason = session.ended().unwrap_or("disconnect");
                let closed = sessions.remove(&key);
                registry.closed(closed, reason);
                registry.changes.send_replace(());
            }
        });
    }
}

impl Attachment {
    /// Ends the session instead of keeping it for a reconnect, unless another socket shares it.
    pub(crate) fn evict(self) {
        let mut sessions = self.registry.sessions.lock().expect("client registry");
        if sessions
            .get(&self.key)
            .is_some_and(|session| session.sockets.len() == 1 && session.sockets[0].0 == self.id)
        {
            let closed = sessions.remove(&self.key);
            self.registry.closed(closed, "evicted");
            self.registry.changes.send_replace(());
        }
        // Dropping the attachment takes the lock.
        drop(sessions);
    }
}

impl Registry {
    pub(super) fn set_home(&self, home: &Path) {
        let _ = self.home.set(home.to_owned());
    }

    pub(super) fn home(&self) -> Option<&Path> {
        self.home.get().map(PathBuf::as_path)
    }

    fn closed(&self, session: Option<Session>, reason: &'static str) {
        if let (Some(session), Some(home)) = (session, self.home.get()) {
            let id = &session.summary.session_id;
            crate::services::plugin::session_closed(home, session.caller, id, reason);
        }
    }

    /// The live or retained session a connection of this client resumes, and its limits.
    pub(crate) fn resumable(&self, key: &Key) -> Option<(String, Limits)> {
        let sessions = self.sessions.lock().expect("client registry");
        let session = sessions
            .get(key)
            .filter(|session| session.ended().is_none())?;
        Some((
            session.summary.session_id.clone(),
            session.limits.borrow().clone(),
        ))
    }

    /// Whose session it is.
    pub(super) fn session_account(&self, session_id: &str) -> Option<String> {
        let sessions = self.sessions.lock().expect("client registry");
        sessions
            .iter()
            .find(|(_, session)| session.summary.session_id == session_id)
            .map(|(key, _)| key.account_id.clone())
    }

    /// Changes what a session and the ones opened through it reach. Returns whether there is one.
    pub(super) fn set_scope(&self, session_id: &str, scope: &Option<SessionScope>) -> bool {
        let sessions = self.sessions.lock().expect("client registry");
        let mut updated = false;
        for session in sessions.values().filter(|session| {
            let summary = &session.summary;
            summary.session_id == session_id
                || summary.via_session_id.as_deref() == Some(session_id)
        }) {
            session
                .limits
                .send_modify(|limits| limits.scope.clone_from(scope));
            updated = true;
        }
        updated
    }

    /// Forgets the sessions that match.
    pub(super) fn revoke(
        &self,
        reason: &'static str,
        matches: impl Fn(Held<'_>) -> bool,
    ) -> HashSet<Key> {
        let mut sessions = self.sessions.lock().expect("client registry");
        let revoked: HashSet<_> = sessions
            .extract_if(|key, session| {
                matches(Held {
                    key,
                    method: session.method,
                    relay: session.uses_relay(),
                    session: Some(&session.summary),
                })
            })
            .map(|(key, session)| {
                self.closed(Some(session), reason);
                key
            })
            .collect();
        if !revoked.is_empty() {
            self.changes.send_replace(());
        }
        revoked
    }

    pub(crate) fn set_retention(&self, duration: Duration) {
        *self.retention.lock().expect("retention") = duration;
    }

    pub(crate) fn live_count(&self) -> usize {
        self.sessions
            .lock()
            .expect("client registry")
            .values()
            .map(|s| s.sockets.len())
            .sum()
    }

    pub(crate) fn attach(
        self: &Arc<Self>,
        ctx: &SessionContext,
        mut identity: Identity,
    ) -> Attachment {
        let method = ctx.auth_method();
        let principal = ctx.principal();
        let key = Key::new(method, &identity.client_id, &principal);
        let id = ctx.connection_id();
        let permissions = identity.permissions.clone();
        let limits = std::mem::take(&mut identity.limits);
        let mut sessions = self.sessions.lock().expect("client registry");
        let mut previous = sessions.remove(&key);
        if let Some(reason) = previous.as_ref().and_then(Session::ended) {
            self.closed(previous.take(), reason);
        }
        let socket = Arc::new(SocketIdentity {
            peer: identity.peer,
            user_agent: identity.user_agent.take(),
            via_session_id: identity.via_session_id.clone(),
            host_link: identity.host_link,
        });
        let mut session = if let Some(mut session) = previous {
            // Retain explicit hello metadata, but recompute inferred defaults for this socket.
            if identity.client_info.is_some() {
                session.client_info = identity.client_info.take();
            }
            session.method = method;
            session.summary = identity.summary(
                method,
                &principal.account_id,
                session.client_info.as_deref(),
                Some(session.summary),
            );
            session.last_identity = socket.clone();
            session.expiry = None;
            session
        } else {
            let client_info = identity.client_info.take();
            Session {
                summary: identity.summary(
                    method,
                    &principal.account_id,
                    client_info.as_deref(),
                    None,
                ),
                method,
                client_info,
                sockets: Vec::new(),
                last_identity: socket.clone(),
                heartbeat: None,
                expiry: None,
                caller: Caller::system(),
                limits: watch::channel(Limits::default()).0,
            }
        };
        session.limits.send_modify(|own| own.merge(limits));
        ctx.set_session_limits(session.limits.subscribe());
        let caller = Caller::session(ctx, &permissions);
        ctx.hosts.set_session_id(session.summary.session_id.clone());
        session.caller = caller.in_session(&session.summary.session_id);
        session.sockets.push((id, socket));
        sessions.insert(key.clone(), session);
        self.changes.send_replace(());
        Attachment {
            registry: self.clone(),
            key,
            id,
        }
    }

    pub(crate) fn set_permissions(&self, ctx: &SessionContext, permissions: &[DaemonPermission]) {
        let id = ctx.connection_id();
        let mut sessions = self.sessions.lock().expect("client registry");
        let mut sessions = sessions.values_mut();
        if let Some(session) =
            sessions.find(|own| own.sockets.iter().any(|(socket, _)| *socket == id))
        {
            session.summary.permissions = permissions.to_vec();
            session.caller = Caller::session(ctx, permissions);
            self.changes.send_replace(());
        }
    }

    pub(crate) fn heartbeat(&self, id: u64, heartbeat: &ClientHeartbeatPayload) {
        if let Some(session) = self
            .sessions
            .lock()
            .expect("client registry")
            .values_mut()
            .find(|s| s.sockets.iter().any(|(socket_id, _)| *socket_id == id))
        {
            session.heartbeat = Some(heartbeat.clone());
        }
    }

    fn snapshot(&self, access: &Access, id: u64, internal: bool) -> Vec<DaemonSessionSummary> {
        let mut result = Vec::new();
        for (key, session) in self.sessions.lock().expect("client registry").iter() {
            let current = session
                .sockets
                .iter()
                .any(|(socket_id, _)| *socket_id == id);
            if !current
                && !internal
                && matches!(
                    session.summary.client_type,
                    ClientType::Cli | ClientType::Mcp
                )
            {
                continue;
            }
            let mut summary = session.visible_summary();
            summary.is_current_session = current;
            summary.socket_count = session.sockets.len() as u64;
            summary.account_label = access.account(&key.account_id).map(|own| own.label);
            summary.credential_id = nullable(
                key.device()
                    .and_then(|device| access.credential(&key.account_id, device)),
            );
            result.push(summary);
        }
        result.sort_by(|a, b| {
            let order = |s: &DaemonSessionSummary| (!s.is_current_session, s.socket_count == 0);
            order(a)
                .cmp(&order(b))
                .then_with(|| a.connected_at.cmp(&b.connected_at))
        });
        result
    }

    pub(crate) async fn list(
        self: &Arc<Self>,
        ctx: &SessionContext,
        access: &Arc<Access>,
        request: DaemonClientsListRequest,
    ) {
        let id = ctx.connection_id();
        let internal = request.include_internal.unwrap_or(false);
        let mut subscription_id = None;
        let mut start = None;
        if request.observe == Some(true) {
            let ids = match ctx.begin_subscription(&request.request_id, None) {
                Ok(ids) => ids,
                Err(message) => {
                    ctx.send_handler_error(
                        request.request_id,
                        "daemon.clients.list.request",
                        message,
                    )
                    .await;
                    return;
                }
            };
            subscription_id = Some(ids.response_id.clone());
            let outbound = ctx.subscription_outbound(&ids.id);
            let response_id = ids.response_id.clone();
            let mut changes = self.changes.subscribe();
            let registry = self.clone();
            let accounts = access.clone();
            let mut disconnect = ctx.disconnect_watch();
            let (ready, started) = tokio::sync::oneshot::channel();
            start = Some(ready);
            let watcher = tokio::spawn(async move {
                tokio::select! {
                    _ = disconnect.wait_for(|done| *done) => {}
                    _ = async {
                        if started.await.is_err() { return; }
                        while changes.changed().await.is_ok() {
                            sleep(Duration::from_millis(100)).await;
                            changes.borrow_and_update();
                            let payload = DaemonClientsChangedPayload {
                                subscription_id: response_id.clone(),
                                sessions: registry.snapshot(&accounts, id, internal),
                            };
                            if !outbound.send_session(SessionOutboundMessage::DaemonClientsChanged { payload: Box::new(payload) }).await { break; }
                        }
                    } => {}
                }
            });
            for release in ctx.register_subscription(
                "daemon-clients",
                ids,
                Box::new(move || {
                    Box::pin(async move {
                        watcher.abort();
                        let _ = watcher.await;
                    })
                }),
            ) {
                release().await;
            }
        }
        let payload = DaemonClientsListResponsePayload {
            request_id: request.request_id,
            subscription_id,
            sessions: self.snapshot(access, id, internal),
        };
        if ctx
            .send_session(SessionOutboundMessage::DaemonClientsListResponse {
                payload: Box::new(payload),
            })
            .await
            && let Some(start) = start
        {
            let _ = start.send(());
        }
    }
}

fn nullable<T>(value: Option<T>) -> OptionalNullable<T> {
    value.map_or(OptionalNullable::Null, OptionalNullable::Value)
}

/// Text a client chose, fit for one line.
pub(crate) fn clean(value: &str) -> Option<String> {
    let text: String = value.chars().filter(|c| !matches!(c, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}') && (!c.is_ascii_control() || c.is_whitespace())).collect();
    let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
    (!text.is_empty()).then_some(text)
}

impl Identity {
    fn summary(
        self,
        method: AuthMethod,
        account_id: &str,
        info: Option<&HelloClientInfo>,
        previous: Option<DaemonSessionSummary>,
    ) -> DaemonSessionSummary {
        let serves_host_link = self
            .host_link
            .then_some(true)
            .or_else(|| previous.as_ref().and_then(|s| s.serves_host_link));
        let (session_id, connected_at, mut app_version) = match previous {
            Some(s) => (s.session_id, s.connected_at, s.app_version),
            None => (
                uuid::Uuid::new_v4().to_string(),
                iso8601_utc_now(),
                RequiredNullable(None),
            ),
        };
        if let Some(version) = self.app_version.filter(|v| !v.is_empty()) {
            app_version = RequiredNullable(clean(&version).map(|v| v.chars().take(64).collect()));
        }
        let auth = method.name();
        DaemonSessionSummary {
            session_id,
            connected_at,
            device_key: Some(format!("client:{account_id}:{}", self.client_id)),
            principal_id: account_id.into(),
            account_id: Some(account_id.into()),
            account_label: None,
            credential_id: OptionalNullable::Null,
            is_current_session: false,
            name: RequiredNullable(
                info.and_then(|i| i.name.as_ref())
                    .and_then(|v| clean(v.as_str())),
            ),
            platform: RequiredNullable(
                info.and_then(|i| i.platform)
                    .map(|p| format!("{p:?}").to_ascii_lowercase()),
            ),
            client_type: self.client_type,
            app_kind: nullable(
                info.and_then(|i| i.app_kind.as_ref())
                    .and_then(|v| clean(v.as_str())),
            ),
            os_name: nullable(
                info.and_then(|i| i.os_name.as_ref())
                    .and_then(|v| clean(v.as_str())),
            ),
            os_version: nullable(
                info.and_then(|i| i.os_version.as_ref())
                    .and_then(|v| clean(v.as_str())),
            ),
            device_model: nullable(
                info.and_then(|i| i.device_model.as_ref())
                    .and_then(|v| clean(v.as_str())),
            ),
            browser_name: nullable(
                info.and_then(|i| i.browser_name.as_ref())
                    .and_then(|v| clean(v.as_str())),
            ),
            app_version,
            transport: DaemonSessionTransport::Direct,
            remote_ip: OptionalNullable::Null,
            ip_source: OptionalNullable::Null,
            auth_method: OptionalNullable::Value(auth.into()),
            via_session_id: self.via_session_id,
            serves_host_link,
            permissions: self.permissions,
            socket_count: 0,
        }
    }
}

impl Session {
    fn visible_summary(&self) -> DaemonSessionSummary {
        let mut s = self.summary.clone();
        // lastIdentity changes only on attach, even if that socket closes first.
        let socket = self
            .sockets
            .last()
            .map_or(&self.last_identity, |(_, socket)| socket);
        if !self.sockets.is_empty() {
            s.via_session_id = self
                .sockets
                .iter()
                .find_map(|(_, socket)| socket.via_session_id.clone());
        }
        if self.sockets.iter().any(|(_, socket)| socket.host_link) {
            s.serves_host_link = Some(true);
        }
        s.transport = match socket.peer {
            _ if s.via_session_id.is_some() => DaemonSessionTransport::Via,
            Peer::LocalIpc => DaemonSessionTransport::LocalIpc,
            Peer::Relay => DaemonSessionTransport::Relay,
            Peer::Hub => DaemonSessionTransport::Hub,
            Peer::Ip(ip) if ip.is_loopback() => DaemonSessionTransport::Local,
            Peer::Ip(_) => DaemonSessionTransport::Direct,
        };
        if s.via_session_id.is_none() {
            let ip = match socket.peer {
                Peer::Ip(ip) => Some(ip.to_string()),
                Peer::LocalIpc | Peer::Relay | Peer::Hub => None,
            };
            s.ip_source = nullable(ip.as_ref().map(|_| DaemonSessionIpSource::Direct));
            s.remote_ip = nullable(ip);
        }
        if let Some(ua) = &socket.user_agent {
            apply_user_agent(&mut s, ua);
        }
        if s.client_type == ClientType::Hub {
            s.name.0.get_or_insert_with(|| "Paseo Hub".into());
        }
        if s.app_kind.is_null() {
            s.app_kind = nullable(match s.client_type {
                ClientType::Hub => Some("hub".into()),
                ClientType::Cli => Some("cli".into()),
                ClientType::Mcp => Some("mcp".into()),
                _ => None,
            });
        }
        s
    }
}

fn apply_user_agent(s: &mut DaemonSessionSummary, ua: &str) {
    let desktop = ua.contains("Electron/");
    if !desktop && s.client_type != ClientType::Browser {
        return;
    }
    if s.app_kind.is_null() {
        s.app_kind = OptionalNullable::Value(if desktop { "desktop" } else { "web" }.into());
    }
    if let Some((_, platform, name)) = [
        (&["iPhone", "iPad", "iPod"][..], "ios", "iOS"),
        (&["Android"], "android", "Android"),
        (&["CrOS"], "web", "ChromeOS"),
        (&["Windows NT", "Win64", "WOW64"], "windows", "Windows"),
        (&["Macintosh", "Mac OS X"], "macos", "macOS"),
        (&["Linux", "X11"], "linux", "Linux"),
    ]
    .into_iter()
    .find(|(keys, _, _)| keys.iter().any(|key| ua.contains(key)))
    {
        if desktop {
            s.platform.0.get_or_insert_with(|| platform.into());
        }
        if s.os_name.is_null() {
            s.os_name = OptionalNullable::Value(name.into());
        }
    }
    if desktop {
        return;
    }
    if let Some((_, name)) = [
        (&["Edg/", "EdgA/", "EdgiOS/"][..], "Edge"),
        (&["OPR/"], "Opera"),
        (&["Firefox/", "FxiOS/"], "Firefox"),
        (&["Chrome/", "CriOS/"], "Chrome"),
        (&["Safari/"], "Safari"),
    ]
    .into_iter()
    .find(|(keys, _)| keys.iter().any(|key| ua.contains(key)))
    {
        if s.browser_name.is_null() {
            s.browser_name = OptionalNullable::Value(name.into());
        }
        s.name.0.get_or_insert_with(|| match &s.os_name {
            OptionalNullable::Value(os) => format!("{name} on {os}"),
            _ => name.into(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn accounts() -> (tempfile::TempDir, Access) {
        let home = tempfile::tempdir().unwrap();
        let access = Access::open(home.path(), Default::default()).unwrap();
        (home, access)
    }

    fn identity(host_link: bool) -> Identity {
        Identity {
            client_id: "shared".into(),
            via_session_id: None,
            host_link,
            client_type: ClientType::Browser,
            client_info: None,
            app_version: None,
            peer: Peer::LocalIpc,
            user_agent: None,
            permissions: vec![],
            limits: Limits::default(),
        }
    }

    #[tokio::test]
    async fn clients_non_host_sibling_preserves_host_link_after_host_disconnects() {
        let (_home, access) = accounts();
        let registry = Arc::new(Registry::default());
        let attach = |id, host_link| {
            let (_tx, rx) = watch::channel(false);
            let (outbound, _frames) = crate::router::outbound_channel(4, rx.clone());
            let ctx = SessionContext::new(id, outbound, rx);
            ctx.set_auth_method(AuthMethod::Unprotected);
            registry.attach(&ctx, identity(host_link))
        };
        let host = attach(1, true);
        let sibling = attach(2, false);
        for (socket, remaining) in [(host, 1), (sibling, 0)] {
            drop(socket);
            let snapshot = registry.snapshot(&access, 0, false).pop().unwrap();
            assert_eq!(snapshot.socket_count, remaining);
            assert_eq!(snapshot.serves_host_link, Some(true));
        }
    }

    #[tokio::test]
    async fn clients_snapshot_uses_attach_order_then_retains_last_attachment() {
        let (_home, access) = accounts();
        let registry = Arc::new(Registry::default());
        let method = AuthMethod::Unprotected;
        let key = Key::new(method, "shared", &Principal::owner(None));
        let summary = identity(true).summary(method, "owner", None, None);
        let socket = |peer, host_link| {
            Arc::new(SocketIdentity {
                peer,
                user_agent: None,
                via_session_id: None,
                host_link,
            })
        };
        let tcp = socket(Peer::Ip("127.0.0.1".parse().unwrap()), false);
        let ipc = socket(Peer::LocalIpc, true);
        registry.sessions.lock().unwrap().insert(
            key.clone(),
            Session {
                summary,
                method,
                client_info: None,
                sockets: vec![(9, tcp), (3, ipc.clone())],
                last_identity: ipc,
                caller: Caller::system(),
                limits: watch::channel(Limits::default()).0,
                heartbeat: None,
                expiry: None,
            },
        );
        let close = |id| {
            drop(Attachment {
                registry: registry.clone(),
                key: key.clone(),
                id,
            })
        };
        let snapshot = || registry.snapshot(&access, 0, false).pop().unwrap();
        assert_eq!(snapshot().transport, DaemonSessionTransport::LocalIpc);
        close(3);
        let live = snapshot();
        assert_eq!(live.transport, DaemonSessionTransport::Local);
        assert_eq!(live.remote_ip, nullable(Some("127.0.0.1".into())));
        assert_eq!(
            live.ip_source,
            nullable(Some(DaemonSessionIpSource::Direct))
        );
        close(9);
        let retained = snapshot();
        assert_eq!(retained.serves_host_link, Some(true));
        assert_eq!(retained.transport, DaemonSessionTransport::LocalIpc);
        assert!(retained.remote_ip.is_null());
        assert!(retained.ip_source.is_null());
    }
}
