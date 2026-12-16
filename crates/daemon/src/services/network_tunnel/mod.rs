mod destination_policy;
mod detection;
mod listeners;
mod session;
pub(crate) mod ticket_store;

use super::DaemonServices;
use crate::{integrations::NetworkInterfaces, router::SessionContext};
use detection::Tailnet;
use listeners::Manager;
use paseo_core::{ListenTarget, parse_listen_string, split_listen};
use paseo_protocol::{
    DaemonTailscaleSetRequestPayload, DaemonTailscaleSetResponsePayload, ExtraListener,
    SessionOutboundMessage as Response, TailscaleStatus,
};
use std::{net::SocketAddr, sync::Arc, time::SystemTime};
use ticket_store::{Identity, TicketStore};
use tokio::sync::Mutex;

pub(crate) struct Network {
    pub(crate) tickets: Mutex<TicketStore>,
    interfaces: Arc<dyn NetworkInterfaces>,
    listeners: Arc<Mutex<Manager>>,
}

#[derive(Clone, Default)]
pub(super) struct ListenerCheck(Arc<Mutex<Manager>>);

impl ListenerCheck {
    pub(super) async fn owns(&self, host: &str, port: u16) -> std::io::Result<bool> {
        if !self.0.lock().await.has_port(port) {
            return Ok(false);
        }
        let host = host.trim_matches(['[', ']']);
        let addresses: Vec<_> = tokio::net::lookup_host((host, port)).await?.collect();
        Ok(self.0.lock().await.owns_destination(&addresses))
    }
}

impl Network {
    pub(super) fn new(interfaces: Arc<dyn NetworkInterfaces>) -> Self {
        Self {
            tickets: Mutex::default(),
            interfaces,
            listeners: Arc::default(),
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
            permissions: ctx.host_identity().1.to_vec(),
            session_id: ctx.connection_id(),
        };
        let now = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as i64;
        let payload = self.tickets.lock().await.issue(request_id, identity, now);
        ctx.send_session(Response::NetworkTunnelCreateTicketResponse {
            payload: Box::new(payload),
        })
        .await;
    }
    pub(crate) async fn start(&self, listen: &str, services: &DaemonServices) {
        let mut entries = split_listen(listen).expect("validated at launch");
        let main = services.bound_listen();
        // Restart callers preserve the bound main socket but omit managed extras.
        if !services.launch_options().listen_override && listen == main.to_string() {
            let home = services.paseo_home.clone();
            if let Ok(Some(saved)) = tokio::task::spawn_blocking(move || {
                let config = paseo_core::read_persisted_config(&home, false).ok()?;
                split_listen(config.daemon?.listen.as_deref()?).ok()
            })
            .await
            {
                entries.extend(saved.into_iter().skip(1));
            }
        }
        let mut manager = self.listeners.lock().await;
        manager.main = Some(main);
        services
            .workspace
            .tunnels()
            .set_listener_check(ListenerCheck(self.listeners.clone()));
        manager.startup = entries.join(",");
        for address in entries.into_iter().skip(1) {
            manager.add(address).await;
        }
    }
    pub(crate) async fn receiver(&self) -> listeners::Receiver {
        self.listeners
            .lock()
            .await
            .receiver
            .take()
            .expect("one accept loop")
    }
    pub(super) async fn shutdown(&self) {
        self.tickets.lock().await.clear();
        let mut manager = self.listeners.lock().await;
        manager.stopped = true;
        for listener in manager.active.drain(..) {
            listener.stop().await;
        }
    }
    async fn inspect(&self) -> Result<Tailnet, String> {
        let source = self.interfaces.clone();
        tokio::task::spawn_blocking(move || Tailnet::inspect(source.as_ref()))
            .await
            .map_err(|_| "Tailscale is unavailable".into())
    }
    pub(crate) async fn status(
        &self,
        services: &DaemonServices,
        ctx: &SessionContext,
    ) -> (TailscaleStatus, Vec<ExtraListener>) {
        let net = self.inspect().await.unwrap_or_default();
        self.listeners.lock().await.describe(&net, services, ctx)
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
            let mut manager = self.listeners.lock().await;
            let (status, extras) = manager.describe(&net, services, ctx);
            if manager.stopped || status.locked_by.is_some() {
                return Err::<_, String>("Tailscale listen address cannot be changed".into());
            }
            let confirmation_required = !request.enabled
                && request.confirmed != Some(true)
                && status.disconnects_current_connection == Some(true);
            let already_enabled = request.enabled && extras.iter().any(|e| net.matches(&e.address));
            if !confirmation_required && !already_enabled {
                let add = if request.enabled {
                    let ip = *net.addresses.first().ok_or("Tailscale is not running")?;
                    Some(SocketAddr::new(ip, services.bound_listen().port()).to_string())
                } else {
                    None
                };
                let startup = manager.startup.clone();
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
                    for (index, extra) in extras.iter().enumerate().rev() {
                        if net.matches(&extra.address) {
                            removed.push(manager.active.remove(index).stop().await);
                        }
                    }
                }
            }
            let (tailscale, extra_listeners) = manager.describe(&net, services, ctx);
            Ok(DaemonTailscaleSetResponsePayload {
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
        let extras: Vec<_> = self.active.iter().map(|l| l.status()).collect();
        (
            net.status(
                services.bound_listen(),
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
