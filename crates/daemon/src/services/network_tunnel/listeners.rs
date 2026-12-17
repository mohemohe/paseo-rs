use super::super::ExtraListener;
use crate::transport::{
    bind_extra,
    listener::{Incoming, Listener},
};
use paseo_protocol::ExtraListenerState;
use std::{
    net::SocketAddr,
    sync::{Arc, RwLock},
    time::Duration,
};
use tokio::{
    sync::{mpsc, watch},
    task::JoinHandle,
};

pub(crate) type Accepted = (Incoming, watch::Receiver<()>);

enum ProbeOutcome {
    Local(std::net::IpAddr),
    BindFailed,
    ConnectFailed(std::io::Error),
    LocalAddrFailed,
}

fn probe_local_address(ip: std::net::IpAddr) -> ProbeOutcome {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, UdpSocket};
    // A UDP connect to a local address routes via loopback and picks that
    // address as the source; a non-local address does not. UDP connect does
    // not send packets, and unlike bind it is not fooled by ip_nonlocal_bind.
    let unspecified: IpAddr = match ip {
        IpAddr::V4(_) => Ipv4Addr::UNSPECIFIED.into(),
        IpAddr::V6(_) => Ipv6Addr::UNSPECIFIED.into(),
    };
    let Ok(socket) = UdpSocket::bind(SocketAddr::new(unspecified, 0)) else {
        return ProbeOutcome::BindFailed;
    };
    if let Err(err) = socket.connect(SocketAddr::new(ip, 9)) {
        return ProbeOutcome::ConnectFailed(err);
    }
    match socket.local_addr() {
        Ok(local) => ProbeOutcome::Local(local.ip()),
        Err(_) => ProbeOutcome::LocalAddrFailed,
    }
}

fn classify_probe(ip: std::net::IpAddr, outcome: ProbeOutcome) -> bool {
    match outcome {
        ProbeOutcome::Local(local) => local == ip,
        // No route to the destination means it is not one of our addresses.
        // Every other connect failure is inconclusive, so treat it as local.
        ProbeOutcome::ConnectFailed(err) => !matches!(
            err.kind(),
            std::io::ErrorKind::NetworkUnreachable | std::io::ErrorKind::HostUnreachable
        ),
        ProbeOutcome::BindFailed | ProbeOutcome::LocalAddrFailed => true,
    }
}

fn is_local_ip(ip: std::net::IpAddr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() {
        return true;
    }
    classify_probe(ip, probe_local_address(ip))
}

pub(crate) fn ipv6_wildcard_is_dual_stack() -> bool {
    #[cfg(target_os = "linux")]
    {
        // The daemon binds via tokio without setting IPV6_V6ONLY, so the
        // socket follows the kernel default.
        match std::fs::read_to_string("/proc/sys/net/ipv6/bindv6only") {
            Ok(value) => value.trim() != "1",
            Err(_) => true,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        // macOS defaults to v6only=0, and Node/libuv binds `::` dual-stack.
        true
    }
}

fn owns_address_with(listener: SocketAddr, dest: SocketAddr, dual_stack: bool) -> bool {
    use std::net::IpAddr;
    if listener.port() != dest.port() {
        return false;
    }
    let bind = listener.ip().to_canonical();
    let dest = dest.ip().to_canonical();
    if bind.is_unspecified() {
        // A wildcard socket serves local addresses of its own family; an IPv6
        // wildcard may also be dual-stack and accept IPv4-mapped destinations.
        let family = match bind {
            IpAddr::V4(_) => dest.is_ipv4(),
            IpAddr::V6(_) => dest.is_ipv6() || dual_stack,
        };
        family && is_local_ip(dest)
    } else {
        // Connecting to an unspecified address of the same family reaches the
        // loopback socket on Linux and macOS.
        bind == dest
            || (bind.is_loopback() && dest.is_unspecified() && bind.is_ipv4() == dest.is_ipv4())
    }
}

struct Active {
    extra: Arc<ExtraListener>,
    task: JoinHandle<()>,
    removed: watch::Sender<()>,
}

pub(super) struct Manager {
    pub main: Option<SocketAddr>,
    main_dual_stack: bool,
    active: RwLock<Vec<Active>>,
    pub sender: std::sync::OnceLock<mpsc::Sender<Accepted>>,
}

impl Default for Manager {
    fn default() -> Self {
        Self::new(None)
    }
}

impl Manager {
    pub fn new(main: Option<SocketAddr>) -> Self {
        Self::with_main_dual_stack(main, ipv6_wildcard_is_dual_stack())
    }

    pub(super) fn with_main_dual_stack(main: Option<SocketAddr>, main_dual_stack: bool) -> Self {
        Self {
            main,
            main_dual_stack,
            active: RwLock::default(),
            sender: std::sync::OnceLock::new(),
        }
    }
    pub fn status(&self) -> Vec<paseo_protocol::ExtraListener> {
        self.active
            .read()
            .unwrap()
            .iter()
            .map(|l| paseo_protocol::ExtraListener {
                address: l.extra.address.clone(),
                state: if l.extra.bound.get().is_some() {
                    ExtraListenerState::Listening
                } else {
                    ExtraListenerState::Waiting
                },
            })
            .collect()
    }

    pub fn extras(&self) -> Vec<SocketAddr> {
        self.active
            .read()
            .unwrap()
            .iter()
            .filter_map(|l| l.extra.bound.get().copied())
            .collect()
    }

    fn extras_with_dual_stack(&self) -> Vec<(SocketAddr, bool)> {
        self.active
            .read()
            .unwrap()
            .iter()
            .filter_map(|l| {
                let addr = *l.extra.bound.get()?;
                // bind_extra records dual_stack right before bound.
                let dual_stack = l.extra.dual_stack.get().copied().unwrap_or(true);
                Some((addr, dual_stack))
            })
            .collect()
    }

    fn bound_addresses(&self) -> impl Iterator<Item = (SocketAddr, bool)> {
        let main = self.main.map(|addr| (addr, self.main_dual_stack));
        main.into_iter().chain(self.extras_with_dual_stack())
    }

    pub fn has_port(&self, port: u16) -> bool {
        self.bound_addresses().any(|(addr, _)| addr.port() == port)
    }

    pub fn owns_destination(&self, addresses: &[SocketAddr]) -> bool {
        self.bound_addresses().any(|(listener, dual_stack)| {
            addresses
                .iter()
                .any(|addr| owns_address_with(listener, *addr, dual_stack))
        })
    }

    pub fn removing_endpoint(&self, endpoint: SocketAddr, desired: &[String]) -> bool {
        self.active.read().unwrap().iter().any(|listener| {
            !desired.contains(&listener.extra.address)
                && listener.extra.bound.get().is_some_and(|addr| {
                    addr.port() == endpoint.port()
                        && (addr.ip().is_unspecified() || addr.ip() == endpoint.ip())
                })
        })
    }

    pub async fn add(&self, address: String) {
        let extra = Arc::new(ExtraListener {
            address,
            bound: Default::default(),
            dual_stack: Default::default(),
        });
        let bound = bind_extra(&extra).await;
        let removed = watch::channel(()).0;
        let task = tokio::spawn(serve(
            extra.clone(),
            bound,
            self.sender.get().expect("accept queue initialized").clone(),
            removed.subscribe(),
        ));
        self.active.write().unwrap().push(Active {
            extra,
            task,
            removed,
        });
    }

    pub async fn remove(&self, matches: impl Fn(&str) -> bool) -> Vec<watch::Sender<()>> {
        let stopped: Vec<_> = self
            .active
            .write()
            .unwrap()
            .extract_if(.., |l| matches(&l.extra.address))
            .collect();
        let mut removed = Vec::new();
        for listener in stopped {
            listener.task.abort();
            let _ = listener.task.await;
            removed.push(listener.removed);
        }
        removed
    }
}

// Both configured and live listeners use the transport's binding and admission paths.
async fn serve(
    extra: Arc<ExtraListener>,
    mut bound: Option<Listener>,
    sender: mpsc::Sender<Accepted>,
    removed: watch::Receiver<()>,
) {
    let listener = loop {
        if let Some(listener) = bound {
            break listener;
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
        bound = bind_extra(&extra).await;
    };
    loop {
        match listener.accept().await {
            Ok(stream) => {
                if sender.send((stream, removed.clone())).await.is_err() {
                    return;
                }
            }
            Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::ErrorKind;
    use tokio::net::TcpListener;

    mod ports {
        include!("../../../tests/support/ports.rs");
    }

    // The probe drops its socket, so keep the listener once we win the bind race.
    async fn occupy() -> (SocketAddr, TcpListener) {
        loop {
            let address = ports::reserved_addr();
            match TcpListener::bind(address).await {
                Ok(listener) => return (address, listener),
                Err(err) if err.kind() == ErrorKind::AddrInUse => continue,
                Err(err) => panic!("failed to occupy {address}: {err}"),
            }
        }
    }

    fn addr(ip: &str, port: u16) -> SocketAddr {
        SocketAddr::new(ip.parse().unwrap(), port)
    }

    #[test]
    fn wildcard_bind_matches_only_local_destinations() {
        let manager = Manager::new(Some(addr("0.0.0.0", 8080)));
        assert!(manager.owns_destination(&[addr("127.0.0.1", 8080)]));
        assert!(manager.owns_destination(&[addr("0.0.0.0", 8080)]));
        assert!(manager.owns_destination(&[addr("::ffff:127.0.0.1", 8080)]));
        assert!(!manager.owns_destination(&[addr("192.0.2.1", 8080)]));
        assert!(!manager.owns_destination(&[addr("::1", 8080)]));
        assert!(!manager.owns_destination(&[addr("127.0.0.1", 8081)]));
    }

    #[test]
    fn v4_mapped_wildcard_bind_matches_local_destinations() {
        let manager = Manager::new(Some(addr("::ffff:0.0.0.0", 8080)));
        assert!(manager.owns_destination(&[addr("127.0.0.1", 8080)]));
        assert!(manager.owns_destination(&[addr("0.0.0.0", 8080)]));
        assert!(!manager.owns_destination(&[addr("192.0.2.1", 8080)]));
    }

    #[test]
    fn ipv6_wildcard_matches_v4_only_when_dual_stack() {
        let listener = addr("::", 8080);
        assert!(!owns_address_with(listener, addr("127.0.0.1", 8080), false));
        assert!(!owns_address_with(
            listener,
            addr("::ffff:127.0.0.1", 8080),
            false
        ));
        assert!(owns_address_with(listener, addr("::1", 8080), false));
        assert!(owns_address_with(listener, addr("127.0.0.1", 8080), true));
        assert!(owns_address_with(
            listener,
            addr("::ffff:127.0.0.1", 8080),
            true
        ));
        assert!(owns_address_with(listener, addr("::1", 8080), true));
        assert!(!owns_address_with(listener, addr("192.0.2.1", 8080), true));
    }

    #[test]
    fn probe_failures_are_treated_as_local_except_unreachable() {
        let ip: std::net::IpAddr = "192.0.2.1".parse().unwrap();
        assert!(classify_probe(ip, ProbeOutcome::BindFailed));
        assert!(classify_probe(ip, ProbeOutcome::LocalAddrFailed));
        assert!(!classify_probe(
            ip,
            ProbeOutcome::ConnectFailed(std::io::Error::from(ErrorKind::NetworkUnreachable))
        ));
        assert!(!classify_probe(
            ip,
            ProbeOutcome::ConnectFailed(std::io::Error::from(ErrorKind::HostUnreachable))
        ));
        assert!(classify_probe(
            ip,
            ProbeOutcome::ConnectFailed(std::io::Error::from(ErrorKind::PermissionDenied))
        ));
        assert!(classify_probe(
            ip,
            ProbeOutcome::ConnectFailed(std::io::Error::from(ErrorKind::AddrInUse))
        ));
        assert!(classify_probe(
            ip,
            ProbeOutcome::Local("192.0.2.1".parse().unwrap())
        ));
        assert!(!classify_probe(
            ip,
            ProbeOutcome::Local("198.51.100.1".parse().unwrap())
        ));
    }

    #[test]
    fn ipv6_wildcard_uses_dual_stack_recorded_at_bind() {
        let listener = addr("::", 8080);
        let v6only = Manager::with_main_dual_stack(Some(listener), false);
        assert!(!v6only.owns_destination(&[addr("127.0.0.1", 8080)]));
        assert!(!v6only.owns_destination(&[addr("::ffff:127.0.0.1", 8080)]));
        assert!(v6only.owns_destination(&[addr("::1", 8080)]));

        let dual_stack = Manager::with_main_dual_stack(Some(listener), true);
        assert!(dual_stack.owns_destination(&[addr("127.0.0.1", 8080)]));
        assert!(dual_stack.owns_destination(&[addr("::ffff:127.0.0.1", 8080)]));
        assert!(dual_stack.owns_destination(&[addr("::1", 8080)]));
    }

    #[tokio::test]
    async fn extra_listener_records_dual_stack_at_bind() {
        let extra = ExtraListener {
            address: "[::]:0".into(),
            bound: Default::default(),
            dual_stack: Default::default(),
        };
        let Some(listener) = bind_extra(&extra).await else {
            return;
        };
        assert!(extra.bound.get().is_some());
        assert_eq!(
            extra.dual_stack.get().copied(),
            Some(ipv6_wildcard_is_dual_stack())
        );
        drop(listener);
    }

    #[test]
    fn is_local_ip_distinguishes_local_and_test_net() {
        use std::net::UdpSocket;
        assert!(is_local_ip("127.0.0.1".parse().unwrap()));
        assert!(is_local_ip("::1".parse().unwrap()));
        assert!(!is_local_ip("192.0.2.1".parse().unwrap()));
        assert!(!is_local_ip("198.51.100.1".parse().unwrap()));
        let Ok(probe) = UdpSocket::bind("0.0.0.0:0") else {
            return;
        };
        if probe.connect("8.8.8.8:80").is_err() {
            return;
        }
        let Ok(local) = probe.local_addr() else {
            return;
        };
        let ip = local.ip();
        if ip.is_unspecified() || ip.is_loopback() {
            return;
        }
        assert!(is_local_ip(ip), "expected {ip} to be local");
    }

    #[test]
    fn specific_bind_matches_only_equivalent_addresses() {
        let manager = Manager::new(Some(addr("127.0.0.1", 8080)));
        assert!(manager.owns_destination(&[addr("127.0.0.1", 8080)]));
        assert!(manager.owns_destination(&[addr("::ffff:127.0.0.1", 8080)]));
        assert!(manager.owns_destination(&[addr("0.0.0.0", 8080)]));
        assert!(!manager.owns_destination(&[addr("::1", 8080)]));
        assert!(!manager.owns_destination(&[addr("127.0.0.2", 8080)]));
        assert!(!manager.owns_destination(&[addr("::", 8080)]));

        let manager = Manager::new(Some(addr("::1", 8080)));
        assert!(manager.owns_destination(&[addr("::1", 8080)]));
        assert!(manager.owns_destination(&[addr("::", 8080)]));
        assert!(!manager.owns_destination(&[addr("0.0.0.0", 8080)]));
    }

    #[tokio::test]
    async fn occupied_address_retries_then_stops() {
        let (address, occupied) = occupy().await;
        let manager = Manager::default();
        let (tx, _rx) = mpsc::channel(32);
        manager.sender.set(tx).unwrap();
        manager.add(address.to_string()).await;
        assert_eq!(manager.status()[0].state, ExtraListenerState::Waiting);
        drop(occupied);
        tokio::time::timeout(Duration::from_secs(6), async {
            while manager.status()[0].state != ExtraListenerState::Listening {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        assert!(manager.owns_destination(&[address]));
        let alias = SocketAddr::new(
            std::net::Ipv6Addr::new(0, 0, 0, 0, 0, 0xffff, 0x7f00, 1).into(),
            address.port(),
        );
        assert!(manager.owns_destination(&[alias]));
        assert!(!manager.owns_destination(&[SocketAddr::new(
            std::net::Ipv6Addr::LOCALHOST.into(),
            address.port()
        )]));
        let task = manager.active.read().unwrap()[0].task.abort_handle();
        manager.remove(|_| true).await;
        assert!(task.is_finished());
        assert!(manager.status().is_empty());
        assert!(!manager.owns_destination(&[address]));

        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                match TcpListener::bind(address).await {
                    Ok(_) => break,
                    Err(err) if err.kind() == ErrorKind::AddrInUse => {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    Err(err) => panic!("failed to rebind {address}: {err}"),
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{address} still in use 2 seconds after manager removal"));
    }
}
