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

    pub fn removing_endpoint(&self, endpoint: SocketAddr, desired: &[String]) -> bool {
        self.active.read().unwrap().iter().any(|listener| {
            !desired.contains(&listener.extra.address)
                && listener.extra.bound.get().is_some_and(|addr| {
                    addr.port() == endpoint.port()
                        && (addr.ip().is_unspecified() || addr.ip() == endpoint.ip())
                })
        })
    }

    fn bound_addresses(&self) -> impl Iterator<Item = SocketAddr> {
        self.main.into_iter().chain(self.extras())
    }

    pub fn has_port(&self, port: u16) -> bool {
        self.bound_addresses().any(|addr| addr.port() == port)
    }

    pub fn owns_destination(&self, addresses: &[SocketAddr]) -> bool {
        self.bound_addresses().any(|listener| {
            let ip = listener.ip().to_canonical();
            addresses.iter().any(|addr| {
                let dest = addr.ip().to_canonical();
                listener.port() == addr.port()
                    && (ip == dest
                        || ip.is_unspecified()
                        || (ip.is_loopback() && (dest.is_loopback() || dest.is_unspecified())))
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
        let alias = SocketAddr::new(std::net::Ipv6Addr::LOCALHOST.into(), address.port());
        assert!(manager.owns_destination(&[alias]));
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
