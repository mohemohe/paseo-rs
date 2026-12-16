use crate::workspace_rpc::{Client, start};
use serde_json::{Value, json};
use std::{fs, time::Duration};

async fn operation(client: &mut Client, id: &Value, action: &str, name: &str) -> Value {
    client.request(json!({"type":format!("workspace.script.{action}.request"),"workspaceId":id,"scriptName":name}),&format!("workspace.script.{action}.response")).await
}

#[tokio::test]
async fn workspace_scripts() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("paseo.json"),json!({"scripts":{
        "check":{"command":"sleep 30 & echo $! > worker.pid; test -n \"$PASEO_WORKTREE_PORT\" && test -f paseo.json"},
        "web":{"type":"service","command":"echo $$ $PASEO_PORT $PASEO_SERVICE_WEB_PORT $PASEO_URL > pid; exec sleep 30"}
    }}).to_string()).unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let mut observer = Client::connect(&daemon, None).await;
    let sub=observer.request(json!({"type":"session.events.set_subscription.request","events":["script_status_update"]}),"session.events.set_subscription.response").await;
    let created=client.request(json!({"type":"workspace.create.request","source":{"kind":"directory","path":dir.path()}}),"workspace.create.response").await;
    let id = &created["workspace"]["id"];
    let list = client
        .request(
            json!({"type":"workspace.script.list.request","workspaceId":id}),
            "workspace.script.list.response",
        )
        .await;
    let scripts = &list["scripts"];
    assert_eq!(scripts.as_array().unwrap().len(), 2);
    assert_eq!(scripts[0]["type"], "script");
    assert_eq!(scripts[1]["type"], "service");
    assert_eq!(scripts[1]["hostname"], "web");
    for s in scripts.as_array().unwrap() {
        assert_eq!(s["lifecycle"], "stopped");
    }
    let fetch = client
        .request(
            json!({"type":"fetch_workspaces_request","subscribe":{}}),
            "fetch_workspaces_response",
        )
        .await;
    assert_eq!(&fetch["entries"][0]["scripts"], scripts);
    let running = operation(&mut client, id, "start", "web").await;
    assert_eq!(running["script"]["lifecycle"], "running", "{running}");
    assert!(running["script"]["port"].is_number());
    let push = observer.event("script_status_update").await;
    assert_eq!(push["subscriptionId"], sub["subscriptionId"]);
    assert_eq!(push["scripts"][1], running["script"]);
    assert_eq!(
        operation(&mut client, id, "start", "web").await["script"],
        running["script"]
    );
    assert_eq!(
        operation(&mut client, id, "stop", "web").await["script"]["lifecycle"],
        "stopped"
    );
    assert_eq!(
        observer.event("script_status_update").await["scripts"][1]["lifecycle"],
        "stopped"
    );
    assert!(operation(&mut client, id, "start", "missing").await["error"].is_string());
    let short = operation(&mut client, id, "start", "check").await;
    assert_eq!(short["script"]["lifecycle"], "running");
    assert_eq!(
        observer.event("script_status_update").await["scripts"][0]["lifecycle"],
        "running"
    );
    let done = observer.event("script_status_update").await;
    assert_eq!(done["scripts"][0]["lifecycle"], "stopped");
    assert_eq!(done["scripts"][0]["exitCode"].as_f64(), Some(0.0));
    let worker = fs::read_to_string(dir.path().join("worker.pid")).unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let status = std::process::Command::new("ps")
                .args(["-o", "stat=", "-p", worker.trim()])
                .output()
                .unwrap();
            // An orphan may briefly be a zombie until its new parent reaps it.
            let state = String::from_utf8(status.stdout).unwrap();
            if state.trim().is_empty() || state.trim().starts_with('Z') {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("background worker survived shell exit");
    let path = dir.path().join("pid");
    if path.exists() {
        fs::remove_file(&path).unwrap();
    }
    let legacy = client
        .request(
            json!({"type":"start_workspace_script_request","workspaceId":id,"scriptName":"web"}),
            "start_workspace_script_response",
        )
        .await;
    assert_eq!(legacy.get("terminalId"), Some(&Value::Null));
    assert!(legacy["error"].is_null(), "{legacy}");
    let event = observer.event("script_status_update").await;
    let port = &event["scripts"][1]["port"];
    let info = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Ok(line) = fs::read_to_string(&path)
                && line.ends_with('\n')
            {
                break line;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    let (pid, env) = info.trim().split_once(' ').unwrap();
    assert_eq!(env, format!("{port} {port} http://localhost:{port}"));
    let archived = client
        .request(
            json!({"type":"archive_workspace_request","workspaceId":id}),
            "archive_workspace_response",
        )
        .await;
    assert!(archived["archivedAt"].is_string(), "{archived}");
    assert!(
        !std::process::Command::new("/bin/kill")
            .args(["-0", pid])
            .output()
            .unwrap()
            .status
            .success()
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn service_range_and_peer_environment() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("config.json"),
        r#"{"worktrees":{"servicePorts":{"portScript":"./missing"}}}"#,
    )
    .unwrap();
    let command = |file: &str| {
        format!(
            "echo $PASEO_PORT $PASEO_SERVICE_API_V2_PORT $PASEO_SERVICE_API_V2_URL $PASEO_SERVICE_WEB_PORT $PASEO_SERVICE_WEB_URL > {file}; exec sleep 30"
        )
    };
    fs::write(
        dir.path().join("paseo.json"),
        json!({
            "worktree":{"servicePorts":{"range":" 31000-31100 "}},
            "scripts":{"web":{"type":"service","command":command("web")},
            "api--v2":{"type":"service","command":command("api")}}
        })
        .to_string(),
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let created=client.request(json!({"type":"workspace.create.request","source":{"kind":"directory","path":dir.path()}}),"workspace.create.response").await;
    let id = &created["workspace"]["id"];
    let mut ports = Vec::new();
    for name in ["web", "api--v2"] {
        let result = operation(&mut client, id, "start", name).await;
        let port = result["script"]["port"]
            .as_u64()
            .unwrap_or_else(|| panic!("{result}"));
        assert!((31000..=31100).contains(&port));
        ports.push(port);
    }
    let (web, api) = (ports[0], ports[1]);
    assert_ne!(web, api);
    for (file, port) in [("web", web), ("api", api)] {
        let line = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let Ok(line) = fs::read_to_string(dir.path().join(file))
                    && line.ends_with('\n')
                {
                    break line;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            line.trim(),
            format!("{port} {api} http://localhost:{api} {web} http://localhost:{web}")
        );
    }
    operation(&mut client, id, "stop", "api--v2").await;
    let fixed = json!({"type":"service","command":"exec sleep 30","port":43210});
    let dynamic = json!({"type":"service","command":"exec sleep 30"});
    let write_config = |peer: &Value, extra: &Value| {
        fs::write(
            dir.path().join("paseo.json"),
            json!({
                "worktree":{"servicePorts":{"range":"31000-31100"}},
                "scripts":{"web":dynamic,"api--v2":peer,"extra":extra}
            })
            .to_string(),
        )
        .unwrap();
    };
    write_config(&dynamic, &dynamic);
    let extra = operation(&mut client, id, "start", "extra").await;
    assert!(extra["script"]["port"].is_number(), "{extra}");
    write_config(&fixed, &fixed);
    assert_eq!(
        operation(&mut client, id, "start", "api--v2").await["error"],
        "Service 'extra' has a duplicate port 43210"
    );
    write_config(&fixed, &dynamic);
    assert_eq!(
        operation(&mut client, id, "start", "api--v2").await["script"]["port"],
        43210
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn service_port_script_context_restart_and_errors() {
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().canonicalize().unwrap();
    let git = |args: &[&str]| {
        let output = std::process::Command::new("git")
            .current_dir(&root)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(output.status.success(), "{output:?}");
    };
    git(&["init", "-b", "main"]);
    git(&[
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "--allow-empty",
        "-m",
        "base",
    ]);
    fs::write(
        home.path().join("config.json"),
        r#"{"daemon":{"listen":"0.0.0.0:6767"}}"#,
    )
    .unwrap();
    let fixture = root.join("pick");
    fs::write(&fixture,r#"#!/bin/sh
printf '%s|%s|%s|%s\n' "$@" > args
printf '%s|%s|%s|%s\n' "$PASEO_SCRIPTNAME" "$PASEO_WORKSPACE_ID" "$PASEO_BRANCH_NAME" "$PASEO_WORKTREE_PATH" > overlay
cat result
"#).unwrap();
    fs::set_permissions(&fixture, fs::Permissions::from_mode(0o755)).unwrap();
    let path = root.join("paseo.json");
    let service = json!({"type":"service","command":"echo $PASEO_BRANCH_NAME $HOST > context; exec sleep 30"});
    fs::write(&path,json!({"worktree":{"servicePorts":{"portScript":" ./pick ","range":"1-1"}},"scripts":{"app":service}}).to_string()).unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let created = client
        .request(
            json!({"type":"workspace.create.request","source":{"kind":"directory","path":root}}),
            "workspace.create.response",
        )
        .await;
    let id = &created["workspace"]["id"];
    git(&["switch", "-c", "feature"]);
    for port in [32123, 32124] {
        fs::write(root.join("result"), format!(" {port}\n")).unwrap();
        let result = operation(&mut client, id, "start", "app").await;
        assert_eq!(result["script"]["port"], port, "{result}");
        tokio::time::timeout(Duration::from_secs(5), async {
            while fs::read_to_string(root.join("context"))
                .unwrap_or_default()
                .is_empty()
            {
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        })
        .await
        .unwrap();
        assert_eq!(
            fs::read_to_string(root.join("context")).unwrap().trim(),
            "feature 127.0.0.1"
        );
        for file in ["args", "overlay"] {
            assert_eq!(
                fs::read_to_string(root.join(file)).unwrap(),
                format!("app|{}|feature|{}\n", id.as_str().unwrap(), root.display())
            );
        }
        assert_eq!(
            operation(&mut client, id, "stop", "app").await["script"]["lifecycle"],
            "stopped"
        );
    }
    fs::write(root.join("result"), "42 43").unwrap();
    assert_eq!(
        operation(&mut client, id, "start", "app").await["error"],
        "Service port script './pick' must print exactly one TCP port"
    );
    let fixed = json!({"type":"service","command":"exec sleep 30","port":43210});
    fs::write(
        &path,
        json!({"scripts":{"z":fixed,"app":fixed}}).to_string(),
    )
    .unwrap();
    assert_eq!(
        operation(&mut client, id, "start", "app").await["error"],
        "Service 'app' has a duplicate port 43210"
    );
    fs::write(
        &path,
        json!({"scripts":{"app":service,"-app":service}}).to_string(),
    )
    .unwrap();
    assert_eq!(
        operation(&mut client, id, "start", "app").await["error"],
        "Service env name collision for APP: app, -app"
    );
    daemon.shutdown().await.unwrap();
}
