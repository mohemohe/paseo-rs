mod destination_policy;
mod detection;
pub(crate) mod listeners;
mod session;
pub(crate) mod ticket_store;

use super::{DaemonServices, password::PasswordStore};
use crate::{integrations::NetworkInterfaces, router::SessionContext};
use detection::Tailnet;
use listeners::Manager;
use paseo_core::{ListenTarget, parse_listen_string, split_listen};
use paseo_protocol::{
    DaemonPermission, DaemonTailscaleSetRequestPayload, DaemonTailscaleSetResponsePayload,
    ExtraListener, SessionOutboundMessage as Response, TailscaleStatus,
};
use std::{net::SocketAddr, sync::Arc, time::SystemTime};
use ticket_store::{Identity, TicketStore};
use tokio::sync::mpsc;
use tokio::sync::{Mutex, MutexGuard, watch};

pub(crate) struct Network {
    pub(crate) tickets: Mutex<TicketStore>,
    interfaces: Arc<dyn NetworkInterfaces>,
    listeners: Arc<Manager>,
    changes: Mutex<ListenerState>,
}

#[derive(Default)]
struct ListenerState {
    startup: String,
    stopped: bool,
}

pub(super) struct ListenerReload<'a> {
    state: MutexGuard<'a, ListenerState>,
    manager: &'a Manager,
}

impl ListenerReload<'_> {
    pub(super) async fn apply(
        &self,
        endpoint: Option<SocketAddr>,
        persisted: Option<&str>,
        payload: &mut paseo_protocol::DaemonConfigReloadResponsePayload,
    ) -> (Vec<watch::Sender<()>>, bool) {
        if self.state.stopped {
            return (Vec::new(), false);
        }
        let entries = match persisted {
            Some(listen) => split_listen(listen).expect("validated listen"),
            None => Vec::new(),
        };
        let desired = if self.manager.main.is_some() {
            entries.get(1..).unwrap_or_default()
        } else {
            &[]
        };
        let before = self.manager.status();
        // split_listen deduplicates extras, and retained listeners keep their order.
        if before.iter().map(|l| &l.address).eq(desired) {
            return (Vec::new(), false);
        }
        let disconnect = endpoint.is_some_and(|addr| self.manager.removing_endpoint(addr, desired));
        let removed = self
            .manager
            .remove(|addr| !desired.iter().any(|a| a == addr))
            .await;
        for address in desired {
            if !before.iter().any(|l| l.address == *address) {
                self.manager.add(address.clone()).await;
            }
        }
        payload.applied_paths.push("daemon.listen".into());
        payload.applied_paths.sort();
        (removed, disconnect)
    }
}

pub(crate) struct TunnelAccess<'a> {
    pub(crate) ceiling: Option<&'a [DaemonPermission]>,
    pub(crate) unprotected_permissions: &'a [DaemonPermission],
    /// Live password state; read on every dial so clearing the password after
    /// a tunnel starts still blocks new self-listener connections.
    pub(crate) password: Arc<PasswordStore>,
}

pub(super) enum TargetResolution {
    Literal,
    Resolved(std::net::IpAddr),
    DaemonListener,
}

#[derive(Clone, Default)]
pub(super) struct ListenerCheck {
    listeners: Arc<Manager>,
    password: Option<Arc<PasswordStore>>,
    unprotected_permissions: Vec<DaemonPermission>,
}

impl ListenerCheck {
    fn new(
        listeners: Arc<Manager>,
        password: Arc<PasswordStore>,
        unprotected_permissions: Vec<DaemonPermission>,
    ) -> Self {
        Self {
            listeners,
            password: Some(password),
            unprotected_permissions,
        }
    }

    pub(super) async fn resolve(&self, host: &str, port: u16) -> std::io::Result<TargetResolution> {
        let literal = host.trim_matches(['[', ']']);
        let may_own = self.listeners.has_port(port);
        if let Ok(ip) = literal.parse::<std::net::IpAddr>() {
            if may_own
                && self
                    .listeners
                    .owns_destination(&[std::net::SocketAddr::new(ip, port)])
            {
                return Ok(TargetResolution::DaemonListener);
            }
            return Ok(TargetResolution::Literal);
        }
        let addresses: Vec<_> = tokio::net::lookup_host((host, port)).await?.collect();
        let Some(first) = addresses.first().copied() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("No addresses found for {host}"),
            ));
        };
        if may_own && self.listeners.owns_destination(&addresses) {
            return Ok(TargetResolution::DaemonListener);
        }
        Ok(TargetResolution::Resolved(first.ip()))
    }

    /// Whether a connection limited to `permissions` would gain permissions by
    /// reaching a daemon listener while it is admitted as Unprotected.
    pub(super) fn exposes_privilege(&self, permissions: &[DaemonPermission]) -> bool {
        let password_unset = self
            .password
            .as_ref()
            .is_none_or(|store| store.hash().is_none());
        password_unset
            && !self
                .unprotected_permissions
                .iter()
                .all(|permission| permissions.contains(permission))
    }
}

impl Network {
    pub(super) fn new(
        interfaces: Arc<dyn NetworkInterfaces>,
        main: Option<SocketAddr>,
        main_dual_stack: bool,
    ) -> Self {
        Self {
            tickets: Mutex::default(),
            interfaces,
            listeners: Arc::new(Manager::with_main_dual_stack(main, main_dual_stack)),
            changes: Mutex::default(),
        }
    }
    pub(crate) async fn issue(
        &self,
        services: &DaemonServices,
        ctx: &SessionContext,
        request_id: String,
    ) {
        let identity = Identity {
            principal_id: services
                .server_info()
                .source_id
                .clone()
                .unwrap_or_else(|| "owner".into()),
            permissions: ctx.host_identity().1,
            session_id: ctx.connection_id(),
        };
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let result = self
            .tickets
            .lock()
            .await
            .issue(request_id.clone(), identity, now);
        let payload = match result {
            Ok(payload) => payload,
            Err(error) => {
                ctx.send_rpc_error(
                    request_id,
                    Some("network.tunnel.create_ticket.request".into()),
                    format!("Failed to generate tunnel ticket: {error}"),
                    None,
                )
                .await;
                return;
            }
        };
        ctx.send_session(Response::NetworkTunnelCreateTicketResponse {
            payload: Box::new(payload),
        })
        .await;
    }
    pub(crate) async fn start(
        &self,
        listen: &str,
        mut extras: Vec<String>,
        services: &DaemonServices,
    ) -> mpsc::Receiver<listeners::Accepted> {
        // Some in-process callers pass only the previously allocated main address.
        if self.listeners.main.is_some()
            && !services.launch_options().listen_override
            && listen == services.bound_listen()
        {
            let home = services.paseo_home.clone();
            if let Ok(Some(saved)) = tokio::task::spawn_blocking(move || {
                let config = paseo_core::read_persisted_config(&home, false).ok()?;
                split_listen(config.daemon?.listen.as_deref()?).ok()
            })
            .await
            {
                extras.extend(saved.into_iter().skip(1));
            }
        }
        let (sender, receiver) = mpsc::channel(32);
        self.listeners.sender.set(sender).expect("one accept loop");
        services
            .workspace
            .tunnels()
            .set_listener_check(ListenerCheck::new(
                self.listeners.clone(),
                Arc::clone(&services.password),
                services
                    .server_info()
                    .permissions
                    .clone()
                    .unwrap_or_default(),
            ));
        self.changes.lock().await.startup = listen.to_owned();
        for address in extras {
            self.listeners.add(address).await;
        }
        receiver
    }

    pub(crate) fn extra_local_addrs(&self) -> Vec<SocketAddr> {
        self.listeners.extras()
    }

    pub(crate) fn restart_listen(&self, main: &str) -> String {
        let mut listen = main.to_owned();
        for extra in self.listeners.status() {
            listen.push(',');
            listen.push_str(&extra.address);
        }
        listen
    }

    pub(super) async fn begin_reload(&self) -> ListenerReload<'_> {
        ListenerReload {
            state: self.changes.lock().await,
            manager: &self.listeners,
        }
    }

    pub(crate) async fn shutdown(&self) {
        self.tickets.lock().await.clear();
        let mut state = self.changes.lock().await;
        state.stopped = true;
        self.listeners.remove(|_| true).await;
    }
    async fn inspect(&self) -> Result<Tailnet, String> {
        let source = self.interfaces.clone();
        tokio::task::spawn_blocking(move || Tailnet::inspect(source.as_ref()))
            .await
            .map_err(|_| "Tailscale is unavailable".into())
    }
    /// Whether a connection to this address of the daemon came over Tailscale.
    pub(crate) async fn is_tailscale(&self, endpoint: SocketAddr) -> bool {
        let ip = endpoint.ip().to_canonical();
        self.inspect()
            .await
            .is_ok_and(|net| net.addresses.contains(&ip))
    }
    pub(crate) async fn status(
        &self,
        services: &DaemonServices,
        ctx: &SessionContext,
    ) -> (TailscaleStatus, Vec<ExtraListener>) {
        let net = self.inspect().await.unwrap_or_default();
        self.listeners.describe(&net, services, ctx)
    }
    pub(crate) async fn set(
        &self,
        services: &DaemonServices,
        ctx: &SessionContext,
        request: DaemonTailscaleSetRequestPayload,
    ) {
        let mut removed = Vec::new();
        let mut disconnect = false;
        let result = async {
            let net = self.inspect().await?;
            let state = self.changes.lock().await;
            let manager = &self.listeners;
            let (status, extras) = manager.describe(&net, services, ctx);
            let main = manager
                .main
                .filter(|_| !state.stopped && status.locked_by.is_none())
                .ok_or_else(|| "Tailscale listen address cannot be changed".to_owned())?;
            let confirmation_required = !request.enabled
                && request.confirmed != Some(true)
                && status.disconnects_current_connection == Some(true);
            let already_enabled = request.enabled && extras.iter().any(|e| net.matches(&e.address));
            if !confirmation_required && !already_enabled {
                let add = if request.enabled {
                    let ip = *net.addresses.first().ok_or("Tailscale is not running")?;
                    Some(SocketAddr::new(ip, main.port()).to_string())
                } else {
                    None
                };
                let startup = state.startup.clone();
                let saved = add.clone();
                let network = net.clone();
                services
                    .daemon_config
                    .update_listen(move |persisted| {
                        updated_listen(persisted.unwrap_or(&startup), saved, &network)
                    })
                    .await?;
                if let Some(address) = add {
                    manager.add(address).await;
                } else {
                    disconnect = status.disconnects_current_connection == Some(true);
                    removed = manager.remove(|address| net.matches(address)).await;
                }
            }
            let (tailscale, extra_listeners) = manager.describe(&net, services, ctx);
            Ok::<_, String>(DaemonTailscaleSetResponsePayload {
                request_id: request.request_id.clone(),
                confirmation_required,
                tailscale,
                extra_listeners,
            })
        }
        .await;
        match result {
            Ok(payload) => {
                ctx.send_session(Response::DaemonTailscaleSetResponse {
                    payload: Box::new(payload),
                })
                .await;
            }
            Err(error) => {
                ctx.send_handler_error(request.request_id, "daemon.tailscale.set.request", &error)
                    .await;
            }
        };
        // Queue a close behind the response so transport drains the writer.
        if disconnect {
            ctx.outbound().send_close(1001, "Listener stopped").await;
        }
        drop(removed);
    }
}
impl Manager {
    fn describe(
        &self,
        net: &Tailnet,
        services: &DaemonServices,
        ctx: &SessionContext,
    ) -> (TailscaleStatus, Vec<ExtraListener>) {
        let extras = self.status();
        (
            net.status(
                self.main,
                services.launch_options().listen_override,
                ctx.local_endpoint,
                &extras,
            ),
            extras,
        )
    }
}

fn updated_listen(
    listen: &str,
    saved: Option<String>,
    network: &Tailnet,
) -> Result<String, String> {
    let mut entries = split_listen(listen).map_err(|e| e.to_string())?;
    if let Some(address) = saved {
        if matches!(
            parse_listen_string(&entries[0]),
            Ok(ListenTarget::Pipe { .. } | ListenTarget::Socket { .. })
        ) {
            return Err("The configured main listener is a socket".into());
        }
        if !entries[1..].contains(&address) {
            entries.push(address);
        }
    } else {
        let mut extras = entries.split_off(1);
        extras.retain(|a| !network.matches(a));
        entries.extend(extras);
    }
    Ok(entries.join(","))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn network_uses_main_dual_stack_recorded_at_bind() {
        let interfaces = || Arc::new(crate::integrations::OfflineNetworkInterfaces::default());
        let listener = SocketAddr::new("::".parse().unwrap(), 8080);
        let v4 = SocketAddr::new("127.0.0.1".parse().unwrap(), 8080);
        let v6 = SocketAddr::new("::1".parse().unwrap(), 8080);

        let v6only = Network::new(interfaces(), Some(listener), false);
        assert!(!v6only.listeners.owns_destination(&[v4]));
        assert!(v6only.listeners.owns_destination(&[v6]));

        let dual_stack = Network::new(interfaces(), Some(listener), true);
        assert!(dual_stack.listeners.owns_destination(&[v4]));
        assert!(dual_stack.listeners.owns_destination(&[v6]));
    }

    fn store(password: Option<&str>, home: &std::path::Path) -> Arc<PasswordStore> {
        if let Some(password) = password {
            let hash = paseo_core::auth::bcrypt_hash(password, 4).unwrap();
            std::fs::write(
                home.join("config.json"),
                serde_json::json!({"daemon":{"auth":{"password":hash}}}).to_string(),
            )
            .unwrap();
        }
        Arc::new(PasswordStore::load(home, None).unwrap())
    }

    #[test]
    fn self_listener_check_only_blocks_when_unprotected_without_full_permissions() {
        let all = vec![
            DaemonPermission::DaemonRead,
            DaemonPermission::DaemonManage,
            DaemonPermission::TunnelManage,
            DaemonPermission::AccessManage,
            DaemonPermission::WorkspaceRead,
            DaemonPermission::WorkspaceWrite,
            DaemonPermission::WorkspaceManage,
            DaemonPermission::AutomationManage,
            DaemonPermission::HubExecute,
        ];
        let home = tempfile::tempdir().unwrap();
        let unprotected = ListenerCheck::new(Arc::default(), store(None, home.path()), all.clone());
        assert!(unprotected.exposes_privilege(&[DaemonPermission::TunnelManage]));
        assert!(unprotected.exposes_privilege(&[DaemonPermission::WorkspaceWrite]));
        assert!(!unprotected.exposes_privilege(&all));

        let protected_home = tempfile::tempdir().unwrap();
        let protected = ListenerCheck::new(
            Arc::default(),
            store(Some("secret"), protected_home.path()),
            all.clone(),
        );
        assert!(!protected.exposes_privilege(&[DaemonPermission::TunnelManage]));
        assert!(!protected.exposes_privilege(&all));
    }
}
