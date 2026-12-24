//! `paseo-rs auth` against a plugin that signs in.
use std::{fs, path::Path, process::Stdio, time::Duration};

use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use serde_json::{Value, json};
use tokio::{io::AsyncWriteExt as _, process::Command, time::timeout};

use crate::{binary, offline_daemon};

const SOURCE: &str = r#"
import { AuthenticationError } from "@getpaseo/plugin/server/authentication";
import { z } from "zod";
export default function contribute(server) {
  let login;
  server.registerAuthenticationSource({
    id: "acme", label: "Acme",
    credential: { id: "acme.v1", schema: z.string() },
    methods: [{ id: "key", label: "API key" }, { id: "policy", label: "Policy" }],
    async status() {
      return login ? { status: "connected", accountLabel: login } : { status: "sign_in_required", reason: "missing" };
    },
    async acquire() { return { status: "available", value: login }; },
    async authenticate(method, flow) {
      if (method === "policy") throw new AuthenticationError("Team policy forbids it.");
      const actions = [{ type: "open_url", url: "https://example.org/keys", label: "Get a key" }];
      const key = await flow.requestInput({ message: "Key?", actions, input: { label: "Key", secret: true } });
      await flow.commit(async () => { login = key + (flow.isLocalClient ? " here" : " elsewhere"); });
    },
    async disconnect() { login = undefined; },
  });
  return () => {};
}
"#;

async fn auth(home: &Path, args: &[&str], stdin: &str, exit: i32) -> (String, String) {
    let mut child = Command::new(binary::paseo_rs())
        .arg("--home")
        .arg(home)
        .arg("auth")
        .args(args)
        .current_dir(home)
        .env_remove("PASEO_HOME")
        .env_remove("PASEO_HOST")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    let _ = input.write_all(stdin.as_bytes()).await;
    drop(input);
    let output = timeout(Duration::from_secs(20), child.wait_with_output())
        .await
        .unwrap_or_else(|_| panic!("timeout: {args:?}"))
        .unwrap();
    assert_eq!(output.status.code(), Some(exit), "{args:?}: {output:?}");
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (text(output.stdout), text(output.stderr))
}

async fn data(home: &Path, args: &[&str], stdin: &str, exit: i32) -> Value {
    let args: Vec<_> = args.iter().copied().chain(["--json"]).collect();
    let (stdout, stderr) = auth(home, &args, stdin, exit).await;
    let printed = if stdout.is_empty() { &stderr } else { &stdout };
    serde_json::from_str(printed).unwrap_or_else(|_| panic!("{args:?}: {printed}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_script_signs_in_one_command_at_a_time() {
    let root = tempfile::tempdir().unwrap();
    let home = &root.path().join("home");
    let plugin = root.path().join("acme-login");
    fs::create_dir_all(home).unwrap();
    fs::create_dir_all(&plugin).unwrap();
    let manifest = json!({"id": "acme-login", "requirements": {"paseo": ">=0.22.0"}});
    fs::write(plugin.join("paseo-plugin.json"), manifest.to_string()).unwrap();
    fs::write(plugin.join("index.server.ts"), SOURCE).unwrap();
    let config = json!({
        "version": 1, "pluginsEnabled": true,
        "plugins": {"acme-login": {"source": "directory", "path": plugin, "enabled": true}},
    });
    fs::write(home.join("config.json"), config.to_string()).unwrap();
    let config = DaemonConfig {
        paseo_home: home.clone(),
        listen: "0".into(),
    };
    let daemon = start_daemon_with_integrations(config, offline_daemon::integrations_for(home))
        .await
        .unwrap();

    let mut sources = data(home, &["ls"], "", 0).await;
    // The daemon starts its plugins, and those read their logins, in their own time.
    for _ in 0..200 {
        if sources[0]["status"]["status"] == "sign_in_required" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        sources = data(home, &["ls"], "", 0).await;
    }
    assert_eq!(sources[0]["id"], "acme", "{sources}");
    let (table, _) = auth(home, &["ls"], "", 0).await;
    assert!(table.contains("sign_in_required  missing"), "{table}");
    assert!(table.contains("key: API key, policy: Policy"), "{table}");

    let missing = data(home, &["login", "other"], "", 1).await;
    assert_eq!(missing["error"]["code"], "AUTH_SOURCE_MISSING");
    let ambiguous = data(home, &["login", "acme"], "", 1).await;
    assert_eq!(
        ambiguous["error"]["message"],
        "Choose --method: key, policy"
    );
    let (failed, progress) = auth(home, &["login", "acme", "--method", "policy"], "", 1).await;
    assert!(failed.contains(": failed\n"), "{failed}");
    assert!(failed.contains("Team policy forbids it."), "{failed}");
    assert!(progress.contains("Resume: paseo-rs auth observe "));

    // Without a terminal, the prompt is left to the next command.
    let waiting = data(home, &["login", "acme", "--method", "key"], "", 2).await;
    let id = waiting["attemptId"].as_str().unwrap();
    let prompt = waiting["attempt"]["prompt"]["id"].as_str().unwrap();
    assert_eq!(
        waiting["next"]["input"],
        format!("paseo-rs auth input {id} --prompt {prompt} --stdin")
    );
    let (shown, _) = auth(home, &["observe", id], "", 0).await;
    assert!(
        shown.contains("Get a key: https://example.org/keys"),
        "{shown}"
    );
    assert!(shown.contains("Input required: Key (secret)"), "{shown}");
    let unsaid = data(home, &["input", id, "--prompt", prompt], "", 1).await;
    assert_eq!(unsaid["error"]["code"], "AUTH_INPUT_REQUIRED");
    let long = "x".repeat(16385);
    let input = ["input", id, "--prompt", prompt, "--stdin"];
    let refused = data(home, &input, &long, 1).await;
    assert_eq!(refused["error"]["code"], "AUTH_INPUT_TOO_LARGE");
    data(home, &input, " Ada \r\n", 0).await;
    let done = data(home, &["observe", id, "--wait"], "", 0).await;
    assert_eq!(done["attempt"]["state"], "succeeded");
    let sources = data(home, &["ls"], "", 0).await;
    let label = &sources[0]["status"]["accountLabel"];
    assert_eq!(label, " Ada  here");

    let revoke = data(home, &["revoke", "acme"], "", 1).await;
    let message = revoke["error"]["message"].as_str().unwrap();
    assert!(message.contains("Revocation is unavailable"), "{message}");
    let gone = data(home, &["disconnect", "acme"], "", 0).await;
    assert_eq!(gone, json!({"sourceId": "acme", "status": "disconnected"}));

    let started = data(home, &["start", "acme", "--method", "key"], "", 0).await;
    let id = started["attemptId"].as_str().unwrap();
    let cancelled = data(home, &["cancel", id], "", 0).await;
    assert_eq!(cancelled["outcome"], "cancelled");
    let again = data(home, &["cancel", id], "", 0).await;
    assert_eq!(again["outcome"], "terminal");
    daemon.shutdown().await.unwrap();
}
