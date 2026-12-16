use paseo_protocol::{ExtraListener, ExtraListenerState};
use std::{io, net::SocketAddr, time::Duration};
use tokio::{
    net::{TcpListener, TcpStream},
    sync::{mpsc, watch},
    task::JoinHandle,
};

type Accepted = (TcpStream, watch::Receiver<()>);
pub(crate) struct Receiver {
    queue: mpsc::Receiver<Accepted>,
    main: watch::Receiver<()>,
}
impl Receiver {
    pub(crate) async fn accept(&mut self, main: &TcpListener) -> io::Result<Accepted> {
        tokio::select! {
            result = main.accept() => result.map(|(stream, _)| (stream, self.main.clone())),
            Some(accepted) = self.queue.recv() => Ok(accepted),
        }
    }
}
pub(super) struct Listener {
    address: String,
    bound_addr: watch::Receiver<Option<SocketAddr>>,
    task: JoinHandle<()>,
    removed: watch::Sender<()>,
}
impl Listener {
    pub fn status(&self) -> ExtraListener {
        ExtraListener {
            address: self.address.clone(),
            state: if self.bound_addr.borrow().is_some() {
                ExtraListenerState::Listening
            } else {
                ExtraListenerState::Waiting
            },
        }
    }
    pub async fn stop(self) -> watch::Sender<()> {
        self.task.abort();
        let _ = self.task.await;
        self.removed
    }
}
pub(super) struct Manager {
    _main: watch::Sender<()>,
    pub main: Option<SocketAddr>,
    pub startup: String,
    pub active: Vec<Listener>,
    pub receiver: Option<Receiver>,
    sender: mpsc::Sender<Accepted>,
    pub stopped: bool,
}
impl Default for Manager {
    fn default() -> Self {
        let (sender, queue) = mpsc::channel(32);
        let (keep_main, main) = watch::channel(());
        Self {
            main: None,
            startup: String::new(),
            active: vec![],
            receiver: Some(Receiver { queue, main }),
            sender,
            _main: keep_main,
            stopped: false,
        }
    }
}
impl Manager {
    fn bound_addresses(&self) -> impl Iterator<Item = SocketAddr> + '_ {
        self.main
            .into_iter()
            .chain(self.active.iter().filter_map(|l| *l.bound_addr.borrow()))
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

    pub async fn add(&mut self, address: String) {
        let initial = TcpListener::bind(&address).await.ok();
        let (listening, bound_addr) =
            watch::channel(initial.as_ref().and_then(|l| l.local_addr().ok()));
        let removed = watch::channel(()).0;
        let task = tokio::spawn(serve(
            address.clone(),
            initial,
            listening,
            self.sender.clone(),
            removed.subscribe(),
        ));
        self.active.push(Listener {
            address,
            bound_addr,
            task,
            removed,
        });
    }
}
async fn serve(
    address: String,
    mut bound: Option<TcpListener>,
    listening: watch::Sender<Option<SocketAddr>>,
    sender: mpsc::Sender<Accepted>,
    mut removed: watch::Receiver<()>,
) {
    loop {
        if let Some(listener) = bound.take() {
            listening.send_replace(listener.local_addr().ok());
            loop {
                tokio::select! {
                    _ = removed.changed() => return,
                    accepted = listener.accept() => {
                        let Ok((stream, _)) = accepted else { break };
                        if sender.send((stream, removed.clone())).await.is_err() {
                            return;
                        }
                    }
                }
            }
            listening.send_replace(None);
        }
        tokio::select! {
            _ = removed.changed() => return,
            _ = tokio::time::sleep(Duration::from_secs(2)) => {
                bound = TcpListener::bind(&address).await.ok();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn occupied_address_retries_then_stops() {
        let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = occupied.local_addr().unwrap();
        let mut manager = Manager::default();
        manager.add(address.to_string()).await;
        assert_eq!(
            manager.active[0].status().state,
            ExtraListenerState::Waiting
        );
        drop(occupied);
        tokio::time::timeout(Duration::from_secs(6), async {
            while manager.active[0].status().state != ExtraListenerState::Listening {
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .unwrap();
        assert!(manager.owns_destination(&[address]));
        let alias = SocketAddr::new(std::net::Ipv6Addr::LOCALHOST.into(), address.port());
        assert!(manager.owns_destination(&[alias]));
        manager.active.pop().unwrap().stop().await;
        assert!(!manager.owns_destination(&[address]));
        TcpListener::bind(address).await.unwrap();
    }
}
