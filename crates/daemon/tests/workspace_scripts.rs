#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;
use serde_json::{Value, json};
use std::{fs, time::Duration};
use workspace_rpc::{Client, start};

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
