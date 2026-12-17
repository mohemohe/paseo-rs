use crate::{binary, fake_claude};
use paseo_daemon::{DaemonConfig, DaemonHandle, start_daemon};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Stdio, time::Duration};
use tempfile::TempDir;
use tokio::{process::Command, time::timeout};

const TIMEOUT: Duration = Duration::from_secs(20);

async fn setup(script: &str) -> (TempDir, DaemonHandle, String) {
    let fake = fake_claude::find().expect("fake Claude is required for agent logs tests");
    let home = tempfile::tempdir().unwrap();
    let config = json!({"agents":{"providers":{"claude":{
        "command":[fake],"env":{"PASEO_FAKE_CLAUDE_SCRIPT":script,"CLAUDE_CONFIG_DIR":home.path().join("claude")}
    }}}});
    fs::write(home.path().join("config.json"), config.to_string()).unwrap();
    let daemon = timeout(
        TIMEOUT,
        start_daemon(DaemonConfig {
            paseo_home: home.path().to_owned(),
            listen: "0".into(),
        }),
    )
    .await
    .unwrap()
    .unwrap();
    let mut args = vec!["--json", "agent", "run", "first prompt"];
    if script == "interrupt" {
        args.push("--no-wait");
    }
    let run: Value = serde_json::from_str(&cli(home.path(), &args, 0).await).unwrap();
    (home, daemon, run["agentId"].as_str().unwrap().to_owned())
}

fn command(home: &Path, args: &[&str]) -> Command {
    let mut cmd = Command::new(binary::paseo_rs());
    cmd.arg("--home")
        .arg(home)
        .args(args)
        .current_dir(home)
        .env_remove("PASEO_HOME")
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_AGENT_ID")
        .env_remove("PASEO_WORKSPACE_ID")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .kill_on_drop(true);
    cmd
}

async fn cli(home: &Path, args: &[&str], exit: i32) -> String {
    let output = timeout(TIMEOUT, command(home, args).output())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(output.status.code(), Some(exit), "{args:?}: {output:?}");
    String::from_utf8(if exit == 0 {
        output.stdout
    } else {
        output.stderr
    })
    .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn logs_history_and_options() {
    let (home, daemon, id) = setup("stream").await;
    let h = home.path();
    let text = cli(h, &["agent", "logs", &id], 0).await;
    assert!(text.contains("Hello world"), "{text}");
    assert_eq!(cli(h, &["logs", &id[..7]], 0).await, text);
    let logs: Value =
        serde_json::from_str(&cli(h, &["agent", "logs", &id, "--json"], 0).await).unwrap();
    assert_eq!(logs["agentId"], id);
    assert!(
        logs["items"]
            .as_array()
            .unwrap()
            .iter()
            .any(|item| item["type"] == "assistant_message")
    );
    assert_eq!(cli(h, &["logs", &id, "--tail", "0"], 0).await, "");
    assert_eq!(
        cli(h, &["logs", &id, "--filter", "USer", "--tail", "1"], 0).await,
        "[User] first prompt\n"
    );
    assert_eq!(
        cli(h, &["logs", &id, "--since", "2999-01-01T00:00:00Z"], 0).await,
        "No activity to display.\n"
    );
    assert!(
        cli(h, &["logs", &id, "--since", "invalid"], 1)
            .await
            .contains("Invalid --since value: invalid")
    );
    assert!(
        cli(h, &["logs", &id, "--tail", "-1"], 1)
            .await
            .contains("Invalid --tail value: -1")
    );
    assert_eq!(
        cli(h, &["agent", "attach"], 1).await,
        "Error: Agent ID required\nUsage: paseo attach <id>\n"
    );
    let error: Value =
        serde_json::from_str(&cli(h, &["logs", &id, "--since", "bad", "--json"], 1).await).unwrap();
    assert_eq!(error["error"]["code"], "INVALID_TIMESTAMP");
    assert!(
        cli(h, &["logs", "does-not-exist"], 1)
            .await
            .contains("No agent found matching: does-not-exist")
    );
    timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
}

#[cfg(unix)]
mod streaming {
    use super::*;
    use tokio::{
        io::{AsyncBufReadExt, BufReader},
        process::{Child, ChildStdout},
    };

    struct Reader {
        child: Child,
        stdout: BufReader<ChildStdout>,
    }
    impl Reader {
        fn spawn(home: &Path, args: &[&str]) -> Self {
            let mut child = command(home, args).spawn().unwrap();
            let stdout = BufReader::new(child.stdout.take().unwrap());
            Self { child, stdout }
        }
        async fn until(&mut self, needle: &str) -> String {
            let mut output = String::new();
            timeout(TIMEOUT, async {
                while !output.contains(needle) {
                    assert_ne!(
                        self.stdout.read_line(&mut output).await.unwrap(),
                        0,
                        "EOF waiting for {needle}: {output}"
                    );
                }
            })
            .await
            .unwrap_or_else(|_| panic!("timeout waiting for {needle}: {output}"));
            output
        }
        async fn stop(mut self, signal: &str, detach: bool) {
            let pid = self.child.id().unwrap().to_string();
            assert!(
                std::process::Command::new("kill")
                    .args([signal, &pid])
                    .status()
                    .unwrap()
                    .success()
            );
            if detach {
                self.until("Detaching from agent...").await;
            }
            assert_eq!(
                timeout(TIMEOUT, self.child.wait())
                    .await
                    .unwrap()
                    .unwrap()
                    .code(),
                Some(0)
            );
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn attach_detaches_without_interrupting() {
        let (home, daemon, id) = setup("interrupt").await;
        let h = home.path();
        let mut reader = Reader::spawn(h, &["attach", &id]);
        let output = reader.until("Attached to agent").await;
        assert!(output.contains("(Press Ctrl+C to detach)"));
        reader.stop("-INT", true).await;
        let rows: Value = serde_json::from_str(&cli(h, &["--json", "ls"], 0).await).unwrap();
        assert_eq!(rows[0]["id"], id);
        assert_eq!(rows[0]["status"], "running");
        cli(h, &["stop", &id], 0).await;
        timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rewind_notifies_follow_and_attach() {
        let (home, daemon, id) = setup("rewind").await;
        let h = home.path();
        let history: Value =
            serde_json::from_str(&cli(h, &["logs", &id, "--json"], 0).await).unwrap();
        let prompt = history["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "user_message")
            .unwrap();
        let message_id = prompt["messageId"]
            .as_str()
            .unwrap_or_else(|| panic!("{prompt}"));
        let mut logs = Reader::spawn(h, &["logs", &id, "-f"]);
        logs.until("Following logs").await;
        let mut attach = Reader::spawn(h, &["attach", &id]);
        attach.until("Attached to agent").await;

        let mut client = paseo_client::DaemonClient::connect(
            &daemon.local_addr().to_string(),
            h,
            TIMEOUT,
            &paseo_client::ClientIdentity::new(
                paseo_protocol::ClientType::Cli,
                "rewind-test",
                "0",
                "rewind-test-id",
            ),
        )
        .await
        .unwrap();
        client
            .rewind_agent(
                &id,
                message_id,
                paseo_protocol::AgentRewindMode::Conversation,
            )
            .await
            .unwrap();
        client.close().await;
        let notice =
            "[Conversation rewound; output since the rewound message is no longer current]\n";
        logs.until(notice).await;
        attach.until(notice).await;
        logs.stop("-INT", false).await;
        attach.stop("-INT", true).await;
        timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn follow_new_turn() {
        let (home, daemon, id) = setup("stream").await;
        let h = home.path();
        let mut reader = Reader::spawn(h, &["logs", &id, "-f"]);
        let history = reader
            .until("--- Following logs (last 10 entries; Ctrl+C to stop) ---")
            .await;
        assert!(history.contains("Hello world"));
        cli(h, &["send", &id, "second prompt"], 0).await;
        let live = reader.until("Hello world").await;
        assert!(live.contains("second prompt"), "{live}");
        reader.stop("-INT", false).await;
        timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn follow_ndjson_and_terminate() {
        let (home, daemon, id) = setup("stream").await;
        let h = home.path();
        let mut child = command(
            h,
            &[
                "agent", "logs", &id, "--follow", "--json", "--tail", "0", "--filter", "user",
            ],
        )
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
        let mut stderr = BufReader::new(child.stderr.take().unwrap());
        let mut banner = String::new();
        timeout(TIMEOUT, async {
            while !banner.contains("Following logs (no history; Ctrl+C to stop)") {
                assert_ne!(stderr.read_line(&mut banner).await.unwrap(), 0, "{banner}");
            }
        })
        .await
        .unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        let mut reader = Reader { child, stdout };
        cli(h, &["send", &id, "second prompt"], 0).await;
        let line = reader.until("second prompt").await;
        let item: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(item["type"], "user_message");
        reader.stop("-TERM", false).await;
        timeout(TIMEOUT, daemon.shutdown()).await.unwrap().unwrap();
    }
}
