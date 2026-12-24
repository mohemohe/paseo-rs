//! A relay as clients and daemons see it: it pairs the connections of the two sides by the ID it
//! gives to each client, and forwards what they send.
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use futures_util::{SinkExt as _, StreamExt as _};
use serde_json::json;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tokio::task::JoinSet;
use tokio_tungstenite::accept_hdr_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

type Pipe = (UnboundedSender<Message>, UnboundedReceiver<Message>);

#[derive(Default)]
struct State {
    control: Option<UnboundedSender<Message>>,
    /// What the daemon's side of a client still has to pick up.
    waiting: HashMap<String, Pipe>,
    next: usize,
    /// Every message that was forwarded.
    seen: Vec<Vec<u8>>,
}

pub struct FakeRelay {
    pub addr: SocketAddr,
    state: Arc<Mutex<State>>,
    _tasks: JoinSet<()>,
}

impl FakeRelay {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let state = Arc::new(Mutex::new(State::default()));
        let mut tasks = JoinSet::new();
        let shared = state.clone();
        tasks.spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                connections.spawn(serve(stream, shared.clone()));
            }
        });
        Self {
            addr,
            state,
            _tasks: tasks,
        }
    }

    pub fn is_daemon_waiting(&self) -> bool {
        let state = self.state.lock().unwrap();
        state
            .control
            .as_ref()
            .is_some_and(|control| !control.is_closed())
    }

    /// Whether the text was readable on its way.
    pub fn saw(&self, text: &str) -> bool {
        let state = self.state.lock().unwrap();
        let mut seen = state.seen.iter();
        seen.any(|message| {
            message
                .windows(text.len())
                .any(|part| part == text.as_bytes())
        })
    }
}

async fn serve(stream: TcpStream, state: Arc<Mutex<State>>) {
    let mut query = HashMap::new();
    #[allow(clippy::result_large_err)]
    let accepted = accept_hdr_async(stream, |request: &Request, response: Response| {
        assert_eq!(request.uri().path(), "/ws");
        assert!(!request.headers().contains_key("authorization"));
        assert!(!request.headers().contains_key("sec-websocket-protocol"));
        for pair in request.uri().query().unwrap_or_default().split('&') {
            let (name, value) = pair.split_once('=').unwrap();
            query.insert(name.to_owned(), value.to_owned());
        }
        Ok(response)
    });
    let mut socket = accepted.await.unwrap();
    assert_eq!(query["v"], "2");
    let (sender, mut receiver, mut announced) = {
        let mut state = state.lock().unwrap();
        if query["role"] == "client" {
            state.next += 1;
            let id = format!("client-{}", state.next);
            let (to_daemon, from_client) = unbounded_channel();
            let (to_client, from_daemon) = unbounded_channel();
            state.waiting.insert(id.clone(), (to_client, from_client));
            let control = state.control.clone();
            let tell = move |kind: &str| {
                if let Some(control) = &control {
                    let message = json!({"type": kind, "connectionId": id});
                    let _ = control.send(Message::text(message.to_string()));
                }
            };
            tell("connected");
            (to_daemon, from_daemon, Some(tell))
        } else if let Some(id) = query.get("connectionId") {
            let (to_client, from_client) = state.waiting.remove(id).unwrap();
            (to_client, from_client, None)
        } else {
            let (control, receiver) = unbounded_channel();
            let waiting: Vec<_> = state.waiting.keys().collect();
            let sync = json!({"type": "sync", "connectionIds": waiting});
            control.send(Message::text(sync.to_string())).unwrap();
            state.control = Some(control);
            (unbounded_channel().0, receiver, None)
        }
    };
    loop {
        tokio::select! {
            message = receiver.recv() => match message {
                Some(message) => if socket.send(message).await.is_err() { break },
                None => break,
            },
            message = socket.next() => match message {
                Some(Ok(message @ (Message::Text(_) | Message::Binary(_)))) => {
                    state.lock().unwrap().seen.push(message.clone().into_data().to_vec());
                    if sender.send(message).is_err() && announced.is_some() { break }
                }
                Some(Ok(message @ Message::Close(_))) => {
                    let _ = sender.send(message);
                    break;
                }
                Some(Ok(_)) => {}
                None | Some(Err(_)) => break,
            },
        }
    }
    if let Some(tell) = announced.take() {
        tell("disconnected");
    }
}
