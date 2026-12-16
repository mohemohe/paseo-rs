use crate::{binary, daemon, fake_claude, interop};
use serde_json::{Value, json};
use std::{env, fs, path::Path, process::Stdio, time::Duration};
use tokio::{process::Command, time::timeout};

fn opted_in(name: &str) -> bool {
    if env::var_os("PASEO_RS_UPSTREAM_PASEO_HOME").is_none() {
        eprintln!("skipping cli_interop::{name}: PASEO_RS_UPSTREAM_PASEO_HOME is not set");
        return false;
    }
    true
}

struct Client<'a> {
    bin: &'a Path,
    host: &'a str,
    home: &'a Path,
    cwd: &'a Path,
}

impl Client<'_> {
    async fn json(&self, args: &[&str]) -> Value {
        let output = timeout(
            Duration::from_secs(45),
            Command::new(self.bin)
                .args(["--host", self.host])
                .args(args)
                .arg("--json")
                .current_dir(self.cwd)
                .env("HOME", self.home)
                .env("PASEO_HOME", self.home.join("state"))
                .env("CLAUDE_CONFIG_DIR", self.home.join("claude"))
                .env_remove("PASEO_HOST")
                .env_remove("PASEO_AGENT_ID")
                .env_remove("PASEO_WORKSPACE_ID")
                .stdin(Stdio::null())
                .kill_on_drop(true)
                .output(),
        )
        .await
        .unwrap_or_else(|_| panic!("timeout: {args:?}"))
        .expect("launch CLI");
        assert!(output.status.success(), "{args:?}: {output:?}");
        serde_json::from_slice(&output.stdout).unwrap_or_else(|_| panic!("{args:?}: {output:?}"))
    }

    async fn conversation(&self) -> (String, Option<String>) {
        let run = self
            .json(&[
                "agent",
                "run",
                "--provider",
                "claude",
                "--wait-timeout",
                "30s",
                "--env",
                "PASEO_FAKE_CLAUDE_SCRIPT=stream",
                "--env",
                "PASEO_FAKE_CLAUDE_REPLY=Hello world",
                "say hello",
            ])
            .await;
        assert_eq!(run["status"], "completed", "{run}");
        let id = run["agentId"].as_str().unwrap();
        let rows = self.json(&["agent", "ls"]).await;
        let row = rows
            .as_array()
            .unwrap()
            .iter()
            .find(|row| row["id"] == id)
            .unwrap_or_else(|| panic!("missing agent {id}: {rows}"));
        let send = self.json(&["agent", "send", id, "again"]).await;
        assert_eq!(send["agentId"], id, "{send}");
        assert_eq!(send["status"], "completed", "{send}");
        let wait = self.json(&["agent", "wait", id]).await;
        assert_eq!(wait["agentId"], id, "{wait}");
        assert_eq!(wait["status"], "idle", "{wait}");
        let logs = self.json(&["agent", "logs", id]).await;
        assert_eq!(logs["agentId"], id, "{logs}");
        let replies = logs["items"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|item| item["type"] == "assistant_message" && item["text"] == "Hello world")
            .count();
        assert_eq!(replies, 2, "{logs}");
        let inspect = self.json(&["agent", "inspect", id]).await;
        assert_eq!(inspect["Id"], id, "{inspect}");
        (
            id.to_owned(),
            row["workspaceId"].as_str().map(str::to_owned),
        )
    }
}

#[tokio::test]
async fn rust_cli_against_upstream_daemon() {
    if !opted_in("rust_cli_against_upstream_daemon") {
        return;
    }
    let (_, host, _) = interop::upstream().unwrap();
    let home = tempfile::tempdir().unwrap();
    let cwd = interop::scratch();
    let client = Client {
        bin: &binary::paseo_rs(),
        host: &host,
        home: home.path(),
        cwd: cwd.path(),
    };
    let status = client.json(&["daemon", "status"]).await;
    assert_eq!(status["status"], "reachable", "{status}");
    let (id, workspace) = client.conversation().await;
    let stop = client.json(&["agent", "stop", &id]).await;
    // The preceding wait already observed an idle agent.
    assert_eq!(stop["stoppedCount"], 0, "{stop}");
    let mut rpc = super::composer_interop::connect(&host, home.path()).await;
    interop::cleanup(&mut rpc, &workspace.expect("agent workspace"), &[&id]).await;
    rpc.close().await;
}

#[tokio::test]
async fn upstream_cli_against_rust_daemon() {
    if !opted_in("upstream_cli_against_rust_daemon") {
        return;
    }
    let bin = env::var_os("PASEO_RS_UPSTREAM_BIN")
        .unwrap_or_else(|| "/Applications/Paseo.app/Contents/Resources/bin/paseo".into());
    let state = tempfile::tempdir().unwrap();
    let fake = fake_claude::find().expect("fake Claude required");
    let config = json!({"agents":{"providers":{"claude":{"command":[fake],"env":{
        "HOME":state.path(), "CLAUDE_CONFIG_DIR":state.path().join("claude"),
        "PASEO_FAKE_CLAUDE_SCRIPT":"stream"
    }}}}});
    fs::write(state.path().join("config.json"), config.to_string()).unwrap();
    let home = tempfile::tempdir().unwrap();
    let cwd = tempfile::tempdir().unwrap();
    let handle = daemon::start_test_daemon(&state).await;
    let addr = handle.local_addr();
    assert!(addr.ip().is_loopback() && !matches!(addr.port(), 0 | 6767));
    let client = Client {
        bin: Path::new(&bin),
        host: &addr.to_string(),
        home: home.path(),
        cwd: cwd.path(),
    };
    client.conversation().await;
    daemon::shutdown_test_daemon(handle).await;
}
