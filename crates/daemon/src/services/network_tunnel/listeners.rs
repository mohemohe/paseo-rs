use paseo_protocol::{ExtraListener, ExtraListenerState};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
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
    listening: Arc<AtomicBool>,
    task: JoinHandle<()>,
    removed: watch::Sender<()>,
}
impl Listener {
    pub fn status(&self) -> ExtraListener {
        ExtraListener {
            address: self.address.clone(),
            state: if self.listening.load(Ordering::Acquire) {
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
    pub async fn add(&mut self, address: String) {
        let initial = TcpListener::bind(&address).await.ok();
        let listening = Arc::new(AtomicBool::new(initial.is_some()));
        let removed = watch::channel(()).0;
        let task = tokio::spawn(serve(
            address.clone(),
            initial,
            listening.clone(),
            self.sender.clone(),
            removed.subscribe(),
        ));
        self.active.push(Listener {
            address,
            listening,
            task,
            removed,
        });
    }
}
async fn serve(
    address: String,
    mut bound: Option<TcpListener>,
    listening: Arc<AtomicBool>,
    sender: mpsc::Sender<Accepted>,
    mut removed: watch::Receiver<()>,
) {
    loop {
        if let Some(listener) = bound.take() {
            listening.store(true, Ordering::Release);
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
            listening.store(false, Ordering::Release);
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
        manager.active.pop().unwrap().stop().await;
        TcpListener::bind(address).await.unwrap();
    }
}
