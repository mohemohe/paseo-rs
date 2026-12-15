#[allow(dead_code)]
#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;
use serde_json::json;
use std::{fs, process::Command};
use workspace_rpc::{Client, start};

#[tokio::test]
async fn palette_permissions_and_diagnostics() {
    let tmp = tempfile::tempdir().unwrap();
    let home = tmp.path().join("private-example");
    fs::create_dir(&home).unwrap();
    fs::write(home.join("daemon.log"), "Bearer never-print-this").unwrap();
    let daemon = start(&home).await;
    let mut reader = Client::connect(&daemon, Some(json!(["daemon.read"]))).await;
    let mut workspace = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    let request = json!({"type":"diagnostics.request"});
    assert_eq!(
        workspace.request(request.clone(), "rpc_error").await["code"],
        "access_denied"
    );
    assert_eq!(
        reader
            .request(
                json!({"type":"directory_suggestions_request","query":""}),
                "rpc_error"
            )
            .await["code"],
        "access_denied"
    );
    let payload = reader.request(request, "diagnostics.response").await;
    let report = payload["diagnostic"].as_str().unwrap();
    for item in [
        "Paseo diagnostics",
        "Version:",
        "PID:",
        "Uptime:",
        "Platform:",
        "PASEO_HOME: [redacted]",
        "Default daemon log: [redacted]/daemon.log",
        "Connected clients: 2",
        "Stored agents: 0",
        "claude:",
        &daemon.local_addr().to_string(),
    ] {
        assert!(report.contains(item), "{item} in {report}");
    }
    assert!(!report.contains(home.to_string_lossy().as_ref()));
    assert!(!report.contains("private-example") && !report.contains("never-print-this"));
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn palette_directory_suggestions() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path();
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .current_dir(root)
            .status()
            .unwrap()
            .success()
    );
    fs::write(root.join(".gitignore"), "ignored/\n*.tmp\n").unwrap();
    for dir in [
        "src",
        "ignored",
        "target",
        ".git/hidden",
        "node_modules",
        "state",
    ] {
        fs::create_dir_all(root.join(dir)).unwrap();
        fs::write(root.join(dir).join("main.rs"), "").unwrap();
    }
    fs::write(root.join("src/main.tmp"), "").unwrap();
    let daemon = start(&root.join("state")).await;
    let mut client = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    let response = "directory_suggestions_response";
    let mut req = json!({"type":"directory_suggestions_request","cwd":root,"query":"mn","includeFiles":true,"includeDirectories":false});
    let files = client.request(req.clone(), response).await;
    assert_eq!(files["error"], json!(null));
    assert_eq!(
        files["entries"],
        json!([{"kind":"file","path":"src/main.rs"}])
    );
    assert_eq!(files["directories"], json!([]));
    req["query"] = json!("");
    req["includeDirectories"] = json!(true);
    let children = client.request(req.clone(), response).await;
    assert_eq!(children["directories"], json!(["src"]));
    assert_eq!(
        children["entries"],
        json!([{"kind":"directory","path":"src"}])
    );
    req["matchMode"] = json!("suffix");
    assert_eq!(
        client.request(req.clone(), response).await["entries"],
        children["entries"]
    );
    fs::write(root.join("main.rs"), "").unwrap();
    req["query"] = json!("MAIN.RS");
    req["limit"] = json!(1);
    assert_eq!(
        client.request(req.clone(), response).await["entries"],
        json!([{"kind":"file","path":"main.rs"}])
    );
    req["query"] = json!("ain.rs");
    assert_eq!(
        client.request(req.clone(), response).await["entries"],
        json!([])
    );
    req["query"] = json!("src/main.rs");
    assert_eq!(
        client.request(req.clone(), response).await["entries"],
        json!([{"kind":"file","path":"src/main.rs"}])
    );
    fs::write(root.join("ignored/.hidden"), "").unwrap();
    req["query"] = json!("ignored/.hidden");
    assert_eq!(
        client.request(req.clone(), response).await["entries"],
        json!([{"kind":"file","path":"ignored/.hidden"}])
    );
    req["query"] = json!("state/main.rs");
    assert_eq!(
        client.request(req.clone(), response).await["entries"],
        json!([])
    );

    let managed = root.join("state/worktrees/project");
    fs::create_dir_all(&managed).unwrap();
    fs::write(managed.join("main.rs"), "").unwrap();
    req["query"] = json!("");
    req["cwd"] = json!(managed);
    assert_eq!(
        client.request(req.clone(), response).await["entries"],
        json!([{"kind":"file","path":"main.rs"}])
    );
    req["cwd"] = json!(root.join("state"));
    assert_eq!(
        client.request(req.clone(), response).await["entries"],
        json!([])
    );
    req["cwd"] = json!(root.join("missing"));
    let missing = client.request(req, response).await;
    assert_eq!(missing["error"], json!(null));
    assert_eq!(missing["entries"], json!([]));
    daemon.shutdown().await.unwrap();
}
