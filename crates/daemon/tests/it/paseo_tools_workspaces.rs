use crate::paseo_tools::Fixture;
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

async fn call(f: &mut Fixture, name: &str, args: Value) -> Value {
    let result = f.call_tool(&f.id.clone(), name, args).await;
    assert_eq!(result["isError"], false, "{name}: {result}");
    result["structuredContent"].clone()
}

async fn fetch(f: &mut Fixture, id: &Value) -> Value {
    f.client
        .request(
            json!({"type":"fetch_workspace_request","workspaceId":id}),
            "fetch_workspace_response",
        )
        .await["workspace"]
        .clone()
}

#[tokio::test]
async fn discovery_and_mutations() {
    let mut f = Fixture::new(None).await;
    let caller = f.id.clone();
    let current = call(&mut f, "inspect_workspace", json!({})).await;
    let id = &current["workspaceId"];
    assert!(id.is_string());
    assert_eq!(current["cwd"], json!(f.cwd.path()));
    let list = f.call_tool(&caller, "list_workspaces", json!({})).await;
    assert!(
        list["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("workspaces_count=1\n\n")
    );
    assert_eq!(
        list["structuredContent"]["workspaces"][0]["workspaceId"],
        *id
    );
    let renamed = call(&mut f, "rename_workspace", json!({"title":" New title "})).await;
    assert_eq!(
        renamed,
        json!({"success":true,"workspaceId":id,"title":"New title"})
    );
    assert_eq!(fetch(&mut f, id).await["title"], "New title");
    let updated = call(
        &mut f,
        "update_workspace",
        json!({"title":"Second","metadata":{"a":1,"b":{"nested":true}}}),
    )
    .await;
    assert_eq!(updated["title"], "Second");
    assert_eq!(fetch(&mut f, id).await["title"], "Second");
    let reset = call(
        &mut f,
        "update_workspace",
        json!({"workspaceId":id,"title":null,"metadata":{"a":null,"b":2}}),
    )
    .await;
    assert_eq!(reset["metadata"], json!({"b":2}));
    assert_eq!(reset.get("title"), Some(&Value::Null));
    assert_eq!(fetch(&mut f, id).await["name"], current["name"]);
    let dir = tempfile::tempdir().unwrap();
    let local = call(
        &mut f,
        "create_workspace",
        json!({
            "isolation":"local","path":dir.path(),"title":"Test local",
            "metadata":{"keep":1,"skip":null}
        }),
    )
    .await;
    assert_eq!(local["cwd"], json!(dir.path()));
    assert_eq!(local["metadata"], json!({"keep":1}));
    let hidden = call(
        &mut f,
        "create_workspace",
        json!({"isolation":"local","background":true}),
    )
    .await;
    assert_eq!(hidden["cwd"], current["cwd"]);
    assert_eq!(hidden["background"], true);
    let all = call(&mut f, "list_workspaces", json!({"includeBackground":true})).await;
    assert_eq!(all["totalCount"], 3);
    let list = call(&mut f, "list_workspaces", json!({"limit":1})).await;
    assert_eq!(list["workspaces"].as_array().unwrap().len(), 1);
    assert_eq!(list["totalCount"], 2);
    assert_eq!(list["hasMore"], true);
    let filtered = call(
        &mut f,
        "list_workspaces",
        json!({"cwd":dir.path(),"query":"TEST"}),
    )
    .await;
    assert_eq!(
        filtered["workspaces"][0]["workspaceId"],
        local["workspaceId"]
    );
    for (name, args) in [
        ("inspect_workspace", json!({"workspaceId":"missing"})),
        ("list_workspaces", json!({"serverId":"remote"})),
        ("list_workspaces", json!({"limit":101})),
    ] {
        assert_eq!(f.call_tool(&caller, name, args).await["isError"], true);
    }
    f.shutdown().await;
}

#[tokio::test]
async fn worktree_archive() {
    let mut f = Fixture::new(None).await;
    let repo = tempfile::tempdir().unwrap();
    for args in [
        &["init", "-b", "main"][..],
        &[
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.com",
            "-c",
            "commit.gpgSign=false",
            "commit",
            "--allow-empty",
            "-m",
            "init",
        ],
        &["branch", "existing"],
    ] {
        assert!(
            Command::new("git")
                .current_dir(repo.path())
                .args(args)
                .output()
                .unwrap()
                .status
                .success()
        );
    }
    for (branch, dirty, force) in [
        ("clean", false, false),
        ("existing", false, false),
        ("dirty", true, false),
        ("forced", true, true),
    ] {
        let mut request = json!({"isolation":"worktree","path":repo.path(),"worktreeSlug":branch});
        if branch == "existing" {
            request["mode"] = json!("checkout-branch");
            request["branch"] = json!(branch);
        } else {
            request["branchName"] = json!(branch);
        }
        let created = call(&mut f, "create_workspace", request).await;
        let path = Path::new(created["cwd"].as_str().unwrap());
        assert_eq!(created["kind"], "worktree");
        assert!(path.join(".git").is_file());
        if dirty {
            fs::write(path.join("dirty"), "retain").unwrap();
        }
        let id = &created["workspaceId"];
        let args = json!({"workspaceId":id,"force":force});
        if dirty && !force {
            let blocked = f.call_tool(&f.id.clone(), "archive_workspace", args).await;
            assert_eq!(blocked["isError"], true, "{blocked}");
            assert_eq!(
                blocked["content"][0]["text"],
                "Archive blocked:\n- 1 file has uncommitted changes that will be deleted.\nNothing was changed."
            );
            assert!(path.join("dirty").exists());
            assert!(!fetch(&mut f, id).await.is_null());
            continue;
        }
        let archive = call(&mut f, "archive_workspace", args).await;
        assert_eq!(archive["workspaceId"], *id);
        assert_eq!(archive["removedDirectory"], true, "{archive}");
        assert!(!path.exists());
        assert!(fetch(&mut f, id).await.is_null());
    }
    f.shutdown().await;
}

#[tokio::test]
async fn configured_scripts() {
    let mut f = Fixture::new(None).await;
    fs::write(
        f.cwd.path().join("paseo.json"),
        r#"{"scripts":{"demo":{"command":"exec sleep 30"}}}"#,
    )
    .unwrap();
    let current = call(&mut f, "inspect_workspace", json!({})).await;
    let args = json!({"workspaceId":current["workspaceId"],"scriptName":"demo"});
    let list = call(&mut f, "list_workspace_scripts", args.clone()).await;
    assert_eq!(list["scripts"][0]["scriptName"], "demo");
    for action in ["start_workspace_script", "stop_workspace_script"] {
        let result = call(&mut f, action, args.clone()).await;
        assert_eq!(result["script"]["scriptName"], "demo");
    }
    f.shutdown().await;
}

#[tokio::test]
async fn local_workspace_resolves_relative_path_from_caller() {
    let mut f = Fixture::new(None).await;
    let child = f.cwd.path().join("child");
    std::fs::create_dir(&child).unwrap();
    let relative = call(
        &mut f,
        "create_workspace",
        json!({"isolation":"local","path":"./child"}),
    )
    .await;
    assert_eq!(relative["cwd"], json!(child));
    f.shutdown().await;
}
