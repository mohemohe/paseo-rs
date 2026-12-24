//! Terminals of the real daemon across its restarts and stops.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream, connect_async};

use crate::binary;

const WAIT: Duration = Duration::from_secs(20);

struct Home {
    home: tempfile::TempDir,
    /// Stands in for the user's home, where the daemon looks for agent settings.
    user: tempfile::TempDir,
}

impl Drop for Home {
    fn drop(&mut self) {
        let _ = self.command(&["stop", "--force"]).output();
    }
}

impl Home {
    fn new() -> Self {
        let home = tempfile::tempdir().unwrap();
        let config = json!({"version":1,"daemon":{"listen":"127.0.0.1:0","relay":{"enabled":false}},
            "agents":{"providers":{"claude":{"enabled":false,"command":[home.path().join("missing-claude")]}}}});
        std::fs::write(home.path().join("config.json"), config.to_string()).unwrap();
        Self {
            home,
            user: tempfile::tempdir().unwrap(),
        }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut command = Command::new(binary::paseo_rs());
        command
            .env("HOME", self.user.path())
            .env("PASEO_HOME", self.home.path())
            .env("SHELL", "/bin/sh")
            .arg("daemon")
            .args(args)
            .arg("--json")
            .stdin(Stdio::null());
        for name in [
            "PASEO_HOST",
            "PASEO_DESKTOP_MANAGED",
            "PASEO_LISTEN",
            "PORT",
            "CLAUDE_CONFIG_DIR",
            "CODEX_HOME",
            "OPENCODE_CONFIG_DIR",
            "XDG_CONFIG_HOME",
            // Read by interactive shells.
            "ENV",
        ] {
            command.env_remove(name);
        }
        command
    }

    fn daemon(&self, args: &[&str]) -> Value {
        let output = self.command(args).output().unwrap();
        assert!(output.status.success(), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap()
    }

    async fn connect(&self) -> Client {
        let status = self.daemon(&["status"]);
        let listen = status["listen"].as_str().unwrap();
        let (socket, _) = connect_async(format!("ws://{listen}/ws")).await.unwrap();
        let mut client = Client(socket);
        let hello = json!({"type":"hello","clientId":"terminal-restart","clientType":"cli","protocolVersion":1});
        client
            .0
            .send(Message::text(hello.to_string()))
            .await
            .unwrap();
        let info = client.receive("status").await;
        assert_eq!(info["features"]["terminalsSurviveRestart"], true, "{info}");
        client
    }

    fn hosts(&self) -> Vec<PathBuf> {
        std::fs::read_dir(self.home.path().join("terminal-hosts"))
            .unwrap()
            .map(|entry| entry.unwrap().path())
            .collect()
    }
}

struct Client(WebSocketStream<MaybeTlsStream<TcpStream>>);

impl Client {
    async fn receive(&mut self, kind: &str) -> Value {
        tokio::time::timeout(WAIT, async {
            loop {
                let Message::Text(text) = self.0.next().await.unwrap().unwrap() else {
                    continue;
                };
                let frame: Value = serde_json::from_str(&text).unwrap();
                if frame["message"]["type"] == kind {
                    break frame["message"]["payload"].clone();
                }
            }
        })
        .await
        .unwrap_or_else(|_| panic!("no {kind}"))
    }

    async fn send(&mut self, message: Value) {
        let frame = json!({"type":"session","message":message});
        self.0.send(Message::text(frame.to_string())).await.unwrap();
    }

    async fn request(&mut self, mut message: Value, response: &str) -> Value {
        message["requestId"] = json!("request");
        self.send(message).await;
        self.receive(response).await
    }

    async fn open_terminal(&mut self, dir: &Path) -> String {
        let created = self
            .request(
                json!({"type":"workspace.create.request","source":{"kind":"directory","path":dir}}),
                "workspace.create.response",
            )
            .await;
        let created = self
            .request(
                json!({"type":"create_terminal_request","cwd":dir,
                    "workspaceId":created["workspace"]["id"],"command":"/bin/sh"}),
                "create_terminal_response",
            )
            .await;
        assert_eq!(created["error"], Value::Null, "{created}");
        created["terminal"]["id"].as_str().unwrap().to_owned()
    }

    async fn run(&mut self, terminal: &str, line: &str) {
        self.send(json!({"type":"terminal_input","terminalId":terminal,
            "message":{"type":"input","data":format!("{line}\r")}}))
            .await;
    }

    /// The lines on the screen once `line` is one of them.
    async fn wait_for(&mut self, terminal: &str, line: &str) -> Vec<String> {
        let started = std::time::Instant::now();
        loop {
            let captured = self
                .request(
                    json!({"type":"capture_terminal_request","terminalId":terminal,"stripAnsi":true}),
                    "capture_terminal_response",
                )
                .await;
            let lines: Vec<String> = serde_json::from_value(captured["lines"].clone()).unwrap();
            if lines.iter().any(|candidate| candidate == line) {
                return lines;
            }
            assert!(started.elapsed() < WAIT, "no {line:?} in {lines:?}");
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    }

    /// Starts a program that ignores the hangup and being asked to end, and returns its pid.
    async fn detach(&mut self, terminal: &str, dir: &Path) -> String {
        let file = dir.join("pid");
        let _ = std::fs::remove_file(&file);
        // As `nohup` does, which needs a login session on macOS.
        let line = "/bin/sh -c 'trap \"\" HUP TERM; echo $$ > pid.new; mv pid.new pid; \
                    while :; do sleep 1; done' >/dev/null 2>&1 &";
        self.run(terminal, line).await;
        let started = std::time::Instant::now();
        while !file.exists() {
            assert!(started.elapsed() < WAIT, "the program did not start");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        std::fs::read_to_string(file).unwrap().trim().to_owned()
    }

    async fn terminals(&mut self) -> Value {
        self.request(
            json!({"type":"list_terminals_request"}),
            "list_terminals_response",
        )
        .await["terminals"]
            .clone()
    }
}

fn runs(pid: impl AsRef<str>) -> bool {
    let probe = Command::new("/bin/kill")
        .args(["-0", pid.as_ref()])
        .output();
    probe.unwrap().status.success()
}

#[tokio::test]
async fn terminals_run_on_while_the_daemon_restarts() {
    let home = Home::new();
    let dir = tempfile::tempdir().unwrap();
    home.daemon(&["start"]);
    let mut client = home.connect().await;
    let terminal = client.open_terminal(dir.path()).await;
    client.run(&terminal, "KEPT=va''lue; echo be''fore").await;
    client.wait_for(&terminal, "before").await;
    let renamed = client
        .request(
            json!({"type":"terminal.rename.request","terminalId":terminal,"title":"build"}),
            "terminal.rename.response",
        )
        .await;
    assert_eq!(renamed["success"], true, "{renamed}");
    let before = client.terminals().await;

    home.daemon(&["restart"]);
    let mut client = home.connect().await;
    assert_eq!(client.terminals().await, before);
    client.wait_for(&terminal, "before").await;
    client.run(&terminal, "echo \"1 $KEPT\"").await;
    client.wait_for(&terminal, "1 value").await;

    // What the program prints while no daemon runs is there for the next one.
    client
        .run(
            &terminal,
            "while [ ! -e go ]; do sleep 0.1; done; echo mean''while; touch done",
        )
        .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let stopped = home.daemon(&["stop", "--keep-terminals"]);
    assert_eq!(stopped["action"], "stopped", "{stopped}");
    std::fs::write(dir.path().join("go"), "").unwrap();
    tokio::time::timeout(WAIT, async {
        while !dir.path().join("done").exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    home.daemon(&["start"]);
    let mut client = home.connect().await;
    let lines = client.wait_for(&terminal, "meanwhile").await;
    assert!(lines.contains(&"1 value".to_owned()), "{lines:?}");
    assert_eq!(client.terminals().await, before);

    // The program ends as usual, and its host with it.
    client.run(&terminal, "exit").await;
    tokio::time::timeout(WAIT, async {
        while !client.terminals().await.as_array().unwrap().is_empty() || !home.hosts().is_empty() {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn stopping_ends_terminals_unless_told_otherwise() {
    let home = Home::new();
    let dir = tempfile::tempdir().unwrap();
    home.daemon(&["start"]);
    let mut client = home.connect().await;
    let terminal = client.open_terminal(dir.path()).await;
    assert!(!home.hosts().is_empty());
    let detached = client.detach(&terminal, dir.path()).await;
    home.daemon(&["restart", "--kill-terminals"]);
    assert_eq!(home.hosts(), Vec::<PathBuf>::new());
    assert!(!runs(&detached), "a program that ignores the hangup ends");

    let mut client = home.connect().await;
    assert_eq!(client.terminals().await, json!([]));
    client.open_terminal(dir.path()).await;
    home.daemon(&["stop"]);
    assert_eq!(home.hosts(), Vec::<PathBuf>::new());

    // Terminals that were kept end with the next plain stop, daemon or not.
    home.daemon(&["start"]);
    let mut client = home.connect().await;
    let terminal = client.open_terminal(dir.path()).await;
    let detached = client.detach(&terminal, dir.path()).await;
    home.daemon(&["stop", "--keep-terminals"]);
    assert!(!home.hosts().is_empty());
    assert!(runs(&detached));
    assert_eq!(home.daemon(&["stop"])["action"], "not_running");
    assert_eq!(home.hosts(), Vec::<PathBuf>::new());
    assert!(!runs(&detached));
}

#[tokio::test]
async fn a_terminal_that_does_not_end_is_reported_and_ended_later() {
    let home = Home::new();
    let dir = tempfile::tempdir().unwrap();
    home.daemon(&["start"]);
    let mut client = home.connect().await;
    client.open_terminal(dir.path()).await;
    let record = home
        .hosts()
        .into_iter()
        .find(|path| path.extension().is_some_and(|kind| kind == "json"))
        .unwrap();
    let record: Value = serde_json::from_slice(&std::fs::read(record).unwrap()).unwrap();
    let signal = |name: &str| {
        let pid = record["pid"].to_string();
        let sent = Command::new("/bin/kill").args([name, &pid]).status();
        assert!(sent.unwrap().success());
    };
    signal("-STOP");
    let output = home
        .command(&["restart", "--kill-terminals"])
        .output()
        .unwrap();
    let error = String::from_utf8_lossy(&output.stderr).into_owned();
    let status = home.command(&["status"]).output().unwrap();
    let mut client = home.connect().await;
    let listed = client.terminals().await;
    signal("-CONT");
    assert!(!output.status.success(), "{output:?}");
    assert!(error.contains("TERMINAL_CLEANUP_NOT_CONFIRMED"), "{error}");
    assert!(error.contains(&record["pid"].to_string()), "{error}");
    assert!(status.status.success(), "{status:?}");
    let shown: Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(
        shown["terminalCleanupUnconfirmed"][0]["pid"], record["pid"],
        "{shown}"
    );
    assert_eq!(
        listed,
        json!([]),
        "a terminal told to end does not come back"
    );
    home.daemon(&["stop"]);
    assert_eq!(home.hosts(), Vec::<PathBuf>::new());
}
