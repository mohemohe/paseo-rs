//! A Paseo Hub for tests: its HTTP API, and the WebSocket that daemons open to it.
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
use tokio_tungstenite::{WebSocketStream, accept_hdr_async};

pub const TOKEN: &str = "an enrollment token of 32 letters";
pub const API_KEY: &str = "a credential of more than 32 letters";

/// What the Hub answers from now on.
pub struct Answers {
    pub enroll: u16,
    pub update: u16,
    pub revoke: u16,
    /// Of the WebSocket: 101 to accept it.
    pub connect: u16,
    /// Whether it says hello itself, as Hubs do now.
    pub introduces_itself: bool,
    /// What polling for the CLI login answers, the last one forever.
    pub polls: Vec<Value>,
}

pub struct Opened {
    pub socket: WebSocketStream<TcpStream>,
    pub authorization: String,
    pub daemon_id: String,
}

pub struct FakeHub {
    pub addr: SocketAddr,
    pub answers: Arc<Mutex<Answers>>,
    /// `{method, path, authorization, body}` of every request to the API.
    requests: mpsc::UnboundedReceiver<Value>,
    sockets: mpsc::UnboundedReceiver<Opened>,
}

impl FakeHub {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let answers = Arc::new(Mutex::new(Answers {
            enroll: 201,
            update: 200,
            revoke: 204,
            connect: 101,
            introduces_itself: true,
            polls: vec![json!({"status": "pending", "interval": 1})],
        }));
        let (request_tx, requests) = mpsc::unbounded_channel();
        let (socket_tx, sockets) = mpsc::unbounded_channel();
        let shared = Arc::clone(&answers);
        tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let served = serve(
                    stream,
                    addr,
                    Arc::clone(&shared),
                    request_tx.clone(),
                    socket_tx.clone(),
                );
                tokio::spawn(served);
            }
        });
        Self {
            addr,
            answers,
            requests,
            sockets,
        }
    }

    pub fn origin(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn answers(&self) -> MutexGuard<'_, Answers> {
        self.answers.lock().unwrap()
    }

    pub async fn request(&mut self) -> Value {
        let request = tokio::time::timeout(Duration::from_secs(15), self.requests.recv()).await;
        request.expect("a request to the Hub").unwrap()
    }

    pub async fn socket(&mut self) -> Opened {
        let socket = tokio::time::timeout(Duration::from_secs(15), self.sockets.recv()).await;
        socket.expect("a WebSocket to the Hub").unwrap()
    }
}

async fn serve(
    mut stream: TcpStream,
    addr: SocketAddr,
    answers: Arc<Mutex<Answers>>,
    requests: mpsc::UnboundedSender<Value>,
    sockets: mpsc::UnboundedSender<Opened>,
) {
    let mut start = [0; 8];
    while stream.peek(&mut start).await.unwrap_or(8) < 8 {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    if &start == b"GET /ws " {
        return open(stream, answers, sockets).await;
    }
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        let Ok(byte) = stream.read_u8().await else {
            return;
        };
        head.push(byte);
    }
    let head = String::from_utf8(head).unwrap();
    let mut lines = head.lines();
    let mut words = lines.next().unwrap().split(' ');
    let (method, path) = (words.next().unwrap(), words.next().unwrap());
    let header = |name: &str| {
        let mut found = lines.clone().filter_map(|line| line.split_once(": "));
        found
            .find(|(own, _)| own.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.to_owned())
    };
    let length = header("content-length").map_or(0, |length| length.parse().unwrap());
    let mut body = vec![0; length];
    stream.read_exact(&mut body).await.unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let (status, answer) = answer(method, path, &body, addr, &mut answers.lock().unwrap());
    let request = json!({"method": method, "path": path, "body": body,
        "authorization": header("authorization")});
    let _ = requests.send(request);
    let text = if answer.is_null() {
        String::new()
    } else {
        answer.to_string()
    };
    let kind = if status < 400 { "json" } else { "problem+json" };
    let response = format!(
        "HTTP/1.1 {status} Status\r\nContent-Type: application/{kind}\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{text}",
        text.len()
    );
    let _ = stream.write_all(response.as_bytes()).await;
}

fn answer(
    method: &str,
    path: &str,
    body: &Value,
    addr: SocketAddr,
    answers: &mut Answers,
) -> (u16, Value) {
    let refused = |status: u16| (status, json!({"title": "Refused", "status": status}));
    match (method, path) {
        ("POST", "/api/daemons/enroll") if answers.enroll == 201 => {
            let enrolled = json!({"daemonId": body["daemonId"],
                "permissions": body["permissions"], "webSocketUrl": format!("ws://{addr}/ws")});
            (201, enrolled)
        }
        ("POST", "/api/daemons/enroll") => refused(answers.enroll),
        ("PATCH", _) if answers.update == 200 => (200, json!({"permissions": body["permissions"]})),
        ("PATCH", _) => refused(answers.update),
        ("DELETE", _) if answers.revoke == 204 => (204, Value::Null),
        ("DELETE", _) => refused(answers.revoke),
        ("POST", "/api/v1/daemons/enrollment-tokens") => (
            201,
            json!({"token": TOKEN, "expiresAt": "2099-01-01T00:00:00Z"}),
        ),
        ("POST", "/api/v1/cli-authorizations") => {
            let page = format!("http://{addr}/activate");
            let started = json!({"deviceCode": "a device code of more than 32 letters",
                "userCode": "ABCD-1234", "verificationUri": page,
                "verificationUriComplete": format!("{page}?code=ABCD-1234"),
                "expiresAt": "2099-01-01T00:00:00Z", "interval": 1});
            (201, started)
        }
        ("POST", "/api/v1/cli-authorizations/poll") => {
            let poll = if answers.polls.len() > 1 {
                answers.polls.remove(0)
            } else {
                answers.polls[0].clone()
            };
            (200, poll)
        }
        _ => refused(404),
    }
}

async fn open(
    stream: TcpStream,
    answers: Arc<Mutex<Answers>>,
    sockets: mpsc::UnboundedSender<Opened>,
) {
    let (status, introduces_itself) = {
        let answers = answers.lock().unwrap();
        (answers.connect, answers.introduces_itself)
    };
    let mut told = [String::new(), String::new()];
    #[allow(clippy::result_large_err)]
    let check = |request: &Request, mut response: Response| {
        assert_eq!(request.headers()["x-paseo-session-protocol"], "1");
        told = ["authorization", "x-paseo-daemon-id"]
            .map(|name| request.headers()[name].to_str().unwrap().to_owned());
        if status != 101 {
            let mut refusal = ErrorResponse::new(None);
            *refusal.status_mut() = status.try_into().unwrap();
            return Err(refusal);
        }
        if introduces_itself {
            let headers = response.headers_mut();
            headers.insert("x-paseo-session-protocol", "1".parse().unwrap());
        }
        Ok(response)
    };
    if let Ok(socket) = accept_hdr_async(stream, check).await {
        let [authorization, daemon_id] = told;
        let _ = sockets.send(Opened {
            socket,
            authorization,
            daemon_id,
        });
    }
}
