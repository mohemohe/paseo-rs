//! `paseo-rs hub` against a Hub on this computer.
use std::{path::Path, process::Stdio, time::Duration};

use paseo_daemon::{DaemonConfig, start_daemon_with_integrations};
use serde_json::{Value, json};
use tokio::{process::Command, time::timeout};

use crate::fake_hub::{API_KEY, FakeHub, TOKEN};
use crate::{binary, offline_daemon};

/// `(stdout, stderr)`. Neither is a terminal, so no browser opens and nothing is asked.
async fn hub(home: &Path, args: &[&str], exit: i32) -> (String, String) {
    let command = Command::new(binary::paseo_rs())
        .arg("--home")
        .arg(home)
        .arg("hub")
        .args(args)
        .current_dir(home)
        .env_remove("PASEO_HOME")
        .env_remove("PASEO_HOST")
        .env_remove("PASEO_HUB_URL")
        .env_remove("PASEO_HUB_API_KEY")
        .stdin(Stdio::null())
        .kill_on_drop(true)
        .output();
    let output = timeout(Duration::from_secs(30), command)
        .await
        .unwrap_or_else(|_| panic!("timeout: {args:?}"))
        .unwrap();
    assert_eq!(output.status.code(), Some(exit), "{args:?}: {output:?}");
    let text = |bytes| String::from_utf8(bytes).unwrap();
    (text(output.stdout), text(output.stderr))
}

async fn data(home: &Path, args: &[&str], exit: i32) -> Value {
    let args: Vec<_> = args.iter().copied().chain(["--json"]).collect();
    let (stdout, stderr) = hub(home, &args, exit).await;
    let printed = if stdout.is_empty() { &stderr } else { &stdout };
    serde_json::from_str(printed).unwrap_or_else(|_| panic!("{args:?}: {printed}"))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_connects_the_daemon_until_logging_out() {
    let mut fake = FakeHub::start().await;
    let origin = &fake.origin();
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let config = DaemonConfig {
        paseo_home: home.to_owned(),
        listen: "0".into(),
    };
    let daemon = start_daemon_with_integrations(config, offline_daemon::integrations_for(home))
        .await
        .unwrap();

    let none = json!({"origin": null, "status": "not_logged_in", "daemonDisconnected": false});
    assert_eq!(data(home, &["logout"], 0).await, none);
    let refused = data(home, &["connect", origin], 1).await;
    assert_eq!(refused["error"]["code"], "HUB_API_KEY_REQUIRED");
    let refused = data(home, &["login", "http://hub.example.org"], 1).await;
    assert_eq!(refused["error"]["code"], "HUB_INVALID_ORIGIN");
    let status = data(home, &["status"], 0).await;
    assert_eq!(status[0]["state"], "not_connected");
    let refused = data(home, &["permissions", "list"], 1).await;
    let message = "This daemon is not connected to a Hub";
    assert_eq!(refused["error"]["message"], message);

    fake.answers().polls = vec![
        json!({"status": "slow_down", "interval": 1}),
        json!({"status": "authorized", "interval": 1, "credential": API_KEY,
            "organizationId": "org"}),
    ];
    let (shown, progress) = hub(home, &["login", origin], 0).await;
    assert!(shown.contains("logged_in"), "{shown}");
    let page = format!("Open {origin}/activate?code=ABCD-1234 to approve CLI login");
    assert!(progress.contains(&page), "{progress}");
    assert!(progress.ends_with("Logged in\n"), "{progress}");
    assert!(!(shown + &progress).contains(API_KEY));
    for path in ["", "/poll", "/poll"] {
        let request = fake.request().await;
        assert_eq!(
            request["path"],
            format!("/api/v1/cli-authorizations{path}"),
            "{request}"
        );
    }

    // The Hub is the one of the login.
    let row = data(home, &["connect", "--permission", "hub.execute"], 0).await;
    assert_eq!(row[0]["hub"], *origin);
    assert_eq!(row[0]["permissions"], "hub.execute");
    let request = fake.request().await;
    assert_eq!(request["path"], "/api/v1/daemons/enrollment-tokens");
    assert_eq!(request["authorization"], format!("Bearer {API_KEY}"));
    let request = fake.request().await;
    assert_eq!(request["path"], "/api/daemons/enroll");
    assert_eq!(request["authorization"], format!("Bearer {TOKEN}"));
    let _socket = fake.socket().await;
    for _ in 0..200 {
        if data(home, &["status"], 0).await[0]["state"] == "connected" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }

    let (shown, progress) = hub(home, &["permissions", "grant", "workspace.read"], 0).await;
    assert_eq!(progress, format!("Granted workspace.read to {origin}\n"));
    assert!(shown.contains("hub.execute, workspace.read"), "{shown}");
    let (shown, _) = hub(home, &["permissions", "list"], 0).await;
    assert!(shown.contains("Run agents for Hub automations"), "{shown}");
    let (_, unknown) = hub(home, &["permissions", "grant", "everything"], 1).await;
    assert!(unknown.contains("expected one of daemon.read"), "{unknown}");

    let gone = data(home, &["logout", "--disconnect-daemon"], 0).await;
    let expected = json!({"origin": origin, "status": "logged_out", "daemonDisconnected": true});
    assert_eq!(gone, expected);
    let status = data(home, &["status"], 0).await;
    assert_eq!(status[0]["state"], "not_connected");
    let gone = data(home, &["disconnect"], 0).await;
    assert_eq!(gone[0]["hub"], Value::Null);
    daemon.shutdown().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_login_that_nobody_approves_is_not_kept() {
    let fake = FakeHub::start().await;
    let home = tempfile::tempdir().unwrap();
    for (status, message) in [
        ("denied", "Hub CLI login was denied"),
        ("expired", "Hub CLI login expired"),
        ("disclosed", "Hub CLI login was already completed"),
    ] {
        fake.answers().polls = vec![json!({"status": status, "interval": 1})];
        let (_, error) = hub(home.path(), &["login", &fake.origin()], 1).await;
        assert!(error.contains(message), "{error}");
    }
    assert!(!home.path().join("hub-credentials.json").exists());
}

/// The next request to the Hub for `path`.
async fn request(hub: &mut FakeHub, path: &str) -> Value {
    loop {
        let request = hub.request().await;
        if request["path"] == path {
            return request;
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn triggers_are_exported_deployed_and_run() {
    let mut fake = FakeHub::start().await;
    let origin = fake.origin();
    let root = tempfile::tempdir().unwrap();
    let home = root.path();
    let at = |args: &[&str]| {
        let own = ["--hub", &origin, "--api-key", "sesame"].map(str::to_owned);
        let args = args.iter().map(|own| (*own).to_owned());
        args.chain(own).collect::<Vec<_>>()
    };
    let ask = async |args: &[&str], exit: i32| {
        let args = at(args);
        let args: Vec<_> = args.iter().map(String::as_str).collect();
        data(home, &args, exit).await
    };

    let projects = ask(&["projects"], 0).await;
    assert_eq!(projects["projects"][0]["slug"], "app");
    let listed = request(&mut fake, "/api/v1/projects").await;
    assert_eq!(listed["authorization"], "Bearer sesame");

    let yaml = "on: { manual.run: {} }\ninputs: { env: { type: string, required: true } }\n";
    let trigger = |name: &str, enabled: bool| {
        json!({"id": "t", "name": name, "enabled": enabled, "format": "single_run",
            "yaml": format!("name: {name}\n{yaml}")})
    };
    fake.answers().triggers = vec![trigger("ship", true), trigger("old", false)];
    let exported = ask(&["export"], 0).await;
    assert_eq!(exported["exported"], 2);
    assert_eq!(ask(&["export"], 0).await["unchanged"], 2);
    let ship = home.join(".paseo/triggers/ship.yml");
    std::fs::write(&ship, "name: ship\nmine: true\n").unwrap();
    let conflict = ask(&["export"], 1).await;
    assert_eq!(conflict["error"]["code"], "HUB_EXPORT_CONFLICT");

    let checked = ask(&["deploy", "--dry-run"], 0).await;
    assert_eq!(checked[1]["name"], "ship");
    assert_eq!(checked[1]["path"], ".paseo/triggers/ship.yml");
    let deployed = ask(&["deploy"], 0).await;
    assert_eq!(deployed[1]["revisionId"], "r1");
    let installed = request(&mut fake, "/api/v1/triggers/install").await;
    assert_eq!(installed["body"]["yaml"], format!("name: old\n{yaml}"));
    assert_eq!(ask(&["export", "--force"], 0).await["exported"], 1);

    std::fs::create_dir(home.join(".paseo/workflows")).unwrap();
    std::fs::write(home.join(".paseo/hub.yml"), "hub").unwrap();
    std::fs::write(home.join(".paseo/workflows/a.yml"), "steps: []").unwrap();
    let deployed = ask(&["deploy", "-p", "app"], 0).await;
    assert_eq!(deployed["versionId"], "v2");
    assert_eq!(deployed["workflows"], 1);
    let sent = request(&mut fake, "/api/v1/configurations/install").await;
    let files = json!([{"path": ".paseo/hub.yml", "content": "hub"},
        {"path": ".paseo/workflows/a.yml", "content": "steps: []"}]);
    assert_eq!(sent["body"], json!({"projectSlug": "app", "files": files}));

    let started = ask(&["run", "ship", " it now ", "-i", "env=prod"], 0).await;
    assert_eq!(started["triggerRunId"], "run-1");
    let sent = request(&mut fake, "/api/v1/manual-runs").await["body"].take();
    assert_eq!(sent["input"], "env=prod it now");
    assert_eq!(sent["actor"], "paseo-cli");
    assert_eq!(sent["deliveryKey"], started["deliveryKey"]);
    let unknown = ask(&["run", "ship", "-i", "who=me"], 1).await;
    assert_eq!(
        unknown["error"]["message"],
        "Trigger \"ship\" has no input \"who\"."
    );
    let unnamed = ask(&["run"], 1).await;
    assert_eq!(unnamed["error"]["code"], "HUB_TRIGGER_REQUIRED");

    let refuse = |code: &str, status: u16| {
        let problem = json!({"title": "No", "status": status, "code": code});
        vec![("/api/v1/manual-runs", problem)]
    };
    fake.answers().problems = refuse("trigger_not_found", 404);
    let missing = ask(&["run", "nothing"], 1).await;
    assert_eq!(missing["error"]["details"], "Manual triggers: ship");
    let disabled = ask(&["run", "old"], 1).await;
    let message = format!("Trigger \"old\" is disabled on {origin}.");
    assert_eq!(disabled["error"]["message"], message);
    fake.answers().problems = refuse("busy", 503);
    let failed = ask(&["run", "ship", "--delivery-key", "again"], 1).await;
    let details = failed["error"]["details"].as_str().unwrap();
    assert!(details.contains("--delivery-key again"), "{details}");
}

/// A person at a terminal.
#[cfg(unix)]
struct Terminal {
    shown: std::sync::Arc<std::sync::Mutex<String>>,
    /// How much of it was read.
    read: usize,
    keyboard: Box<dyn std::io::Write + Send>,
    command: Box<dyn portable_pty::Child + Send + Sync>,
    _screen: Box<dyn portable_pty::MasterPty + Send>,
}

#[cfg(unix)]
impl Terminal {
    fn start(home: &Path, project: &Path, args: &[&str]) -> Self {
        use portable_pty::{CommandBuilder, PtySize, native_pty_system};
        let pair = native_pty_system().openpty(PtySize::default()).unwrap();
        let mut command = CommandBuilder::new(binary::paseo_rs());
        command.arg("--home");
        command.arg(home);
        command.args(args);
        command.cwd(project);
        for name in [
            "PASEO_HOME",
            "PASEO_HOST",
            "PASEO_HUB_URL",
            "PASEO_HUB_API_KEY",
        ] {
            command.env_remove(name);
        }
        // The browser of these tests.
        let path = std::env::var("PATH").unwrap();
        command.env("PATH", format!("{}:{path}", home.join("bin").display()));
        let child = pair.slave.spawn_command(command).unwrap();
        let mut screen = pair.master.try_clone_reader().unwrap();
        let shown = std::sync::Arc::<std::sync::Mutex<String>>::default();
        let sink = shown.clone();
        std::thread::spawn(move || {
            let mut bytes = [0; 4096];
            while let Ok(read @ 1..) = std::io::Read::read(&mut screen, &mut bytes) {
                let text = String::from_utf8_lossy(&bytes[..read]);
                sink.lock().unwrap().push_str(&text);
            }
        });
        Self {
            shown,
            read: 0,
            keyboard: pair.master.take_writer().unwrap(),
            command: child,
            _screen: pair.master,
        }
    }

    async fn see(&mut self, text: &str) {
        for _ in 0..1200 {
            let shown = self.shown.lock().unwrap().clone();
            if let Some(at) = shown[self.read..].find(text) {
                self.read += at + text.len();
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("no {text:?} in {}", self.shown.lock().unwrap());
    }

    async fn answer(&mut self, question: &str, answer: &str) {
        self.see(question).await;
        std::io::Write::write_all(&mut self.keyboard, format!("{answer}\n").as_bytes()).unwrap();
    }

    fn end(mut self) {
        let status = self.command.wait().unwrap();
        assert!(status.success(), "{}", self.shown.lock().unwrap());
    }
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_person_is_led_from_the_login_to_a_first_trigger() {
    use std::os::unix::fs::PermissionsExt as _;

    let mut fake = FakeHub::start().await;
    let origin = &fake.origin();
    let root = tempfile::tempdir().unwrap();
    let (home, project) = (&root.path().join("home"), &root.path().join("project"));
    std::fs::create_dir_all(home.join("bin")).unwrap();
    std::fs::create_dir_all(project).unwrap();
    for name in ["open", "xdg-open"] {
        let script = format!("#!/bin/sh\necho \"$1\" >> '{}/opened'\n", home.display());
        let path = home.join("bin").join(name);
        std::fs::write(&path, script).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let fake_claude = crate::fake_claude::find().unwrap();
    let mut providers = json!({"claude": {"command": [fake_claude],
        "env": {"PASEO_FAKE_CLAUDE_SCRIPT": "stream"}}});
    // None of the agents on this computer may start.
    for other in [
        "codex",
        "copilot",
        "opencode",
        "pi",
        "omp",
        "antigravity",
        "muse",
    ] {
        providers[other] = json!({"enabled": false});
    }
    let config = json!({"agents": {"providers": providers}});
    std::fs::write(home.join("config.json"), config.to_string()).unwrap();
    let config = DaemonConfig {
        paseo_home: home.clone(),
        listen: "0".into(),
    };
    let daemon = start_daemon_with_integrations(config, offline_daemon::integrations_for(home))
        .await
        .unwrap();

    fake.answers().polls = vec![json!({"status": "authorized", "interval": 1,
        "credential": API_KEY, "organizationId": "org"})];
    let mut terminal = Terminal::start(home, project, &["hub", "login", origin]);
    terminal.answer("[Y/n]", "").await;
    terminal.answer("[y/N]", "y").await;
    let _socket = fake.socket().await;
    terminal.see("Or scaffold triggers as code").await;
    terminal.see("logged_in").await;
    terminal.end();
    let opened = std::fs::read_to_string(home.join("opened")).unwrap();
    assert_eq!(opened, format!("{origin}/activate?code=ABCD-1234\n"));

    let mut terminal = Terminal::start(home, project, &["hub", "init"]);
    terminal.answer("Choose 1-2 [2]:", "").await;
    terminal.answer("Custom Hub URL", "").await;
    terminal.see("Using Slack — Acme").await;
    terminal.see("Connected as studio").await;
    terminal.answer("Choose 1-1:", "1").await;
    terminal.see("Starter agent model").await;
    terminal.answer("Choose 1-", "1").await;
    terminal.see("Starter agent mode").await;
    terminal.answer("Choose 1-", "1").await;
    terminal.answer("Your Slack member ID", "U123").await;
    terminal.answer("Deploy now? [Y/n]", "").await;
    terminal.see("Hub is ready").await;
    terminal.end();
    let yaml = std::fs::read_to_string(project.join(".paseo/triggers/slack-help.yml")).unwrap();
    assert!(yaml.contains("U123"), "{yaml}");
    let installed = request(&mut fake, "/api/v1/triggers/install").await;
    assert_eq!(installed["body"]["yaml"], yaml);

    let mut terminal = Terminal::start(home, project, &["hub", "logout"]);
    terminal.answer("[y/N]", "").await;
    terminal.see("logged_out").await;
    terminal.end();
    daemon.shutdown().await.unwrap();
}
