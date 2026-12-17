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

fn is_local_ip(ip: std::net::IpAddr) -> bool {
    if ip.is_unspecified() || ip.is_loopback() {
        return true;
    }
    // Binding an ephemeral socket succeeds only for addresses assigned to this
    // host, which is the interface list without an extra dependency.
    std::net::TcpListener::bind(SocketAddr::new(ip, 0)).is_ok()
}

fn owns_address(listener: SocketAddr, dest: SocketAddr) -> bool {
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
            IpAddr::V6(_) => true,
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

#[derive(Default)]
pub(super) struct Manager {
    pub main: Option<SocketAddr>,
    active: RwLock<Vec<Active>>,
    pub sender: std::sync::OnceLock<mpsc::Sender<Accepted>>,
}

impl Manager {
    pub fn new(main: Option<SocketAddr>) -> Self {
        Self {
            main,
            ..Default::default()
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

    fn bound_addresses(&self) -> impl Iterator<Item = SocketAddr> {
        self.main.into_iter().chain(self.extras())
    }

    pub fn has_port(&self, port: u16) -> bool {
        self.bound_addresses().any(|addr| addr.port() == port)
    }

    pub fn owns_destination(&self, addresses: &[SocketAddr]) -> bool {
        self.bound_addresses()
            .any(|listener| addresses.iter().any(|addr| owns_address(listener, *addr)))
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
