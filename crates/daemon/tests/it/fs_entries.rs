use crate::workspace_rpc::{Client, start};
use serde_json::{Value, json};
use std::{fs, path::Path, process::Command};

async fn entry(client: &mut Client, cwd: &Path, op: &str, mut args: Value, success: bool) -> Value {
    args["type"] = json!(format!("fs.entry.{op}.request"));
    args["cwd"] = json!(cwd);
    let result = client
        .request(args.clone(), &format!("fs.entry.{op}.response"))
        .await;
    assert_eq!(result["cwd"], json!(cwd));
    let source = if op == "create" { "parentPath" } else { "path" };
    assert_eq!(result[source], args[source]);
    assert_eq!(result["success"], success, "{result}");
    assert_eq!(result.get("error").unwrap().is_null(), success, "{result}");
    result
}

fn git(cwd: &Path, args: &[&str]) -> Vec<u8> {
    let output = Command::new("git")
        .current_dir(cwd)
        .args(args)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    output.stdout
}

#[tokio::test]
async fn create_duplicate_rename_and_delete() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let dir = json!({"parentPath":".","kind":"directory","name":"src.v1"});
    assert_eq!(
        entry(&mut client, cwd, "create", dir, true).await["path"],
        "src.v1"
    );
    let file = json!({"parentPath":"src.v1","kind":"file","name":" foo.txt "});
    assert_eq!(
        entry(&mut client, cwd, "create", file.clone(), true).await["path"],
        "src.v1/foo.txt"
    );
    let source = cwd.join("src.v1/foo.txt");
    assert!(source.is_file());
    fs::write(&source, "hello").unwrap();
    let exists = entry(&mut client, cwd, "create", file, false).await;
    assert_eq!(exists["error"], "\"foo.txt\" already exists");
    assert_eq!(exists.get("path"), Some(&Value::Null));
    for path in ["src.v1/foo copy.txt", "src.v1/foo copy 2.txt"] {
        let result = entry(
            &mut client,
            cwd,
            "duplicate",
            json!({"path":"src.v1/foo.txt"}),
            true,
        )
        .await;
        assert_eq!(result["duplicatedPath"], path);
        assert_eq!(fs::read(cwd.join(path)).unwrap(), b"hello");
    }
    for (name, copy) in [(".env", ".env copy"), ("a.tar.gz", "a.tar copy.gz")] {
        fs::write(cwd.join(name), "data").unwrap();
        assert_eq!(
            entry(&mut client, cwd, "duplicate", json!({"path":name}), true).await["duplicatedPath"],
            copy
        );
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink("foo.txt", cwd.join("src.v1/link")).unwrap();
    let duplicate = entry(
        &mut client,
        cwd,
        "duplicate",
        json!({"path":"src.v1"}),
        true,
    )
    .await;
    assert_eq!(duplicate["duplicatedPath"], "src.v1 copy");
    assert_eq!(fs::read(cwd.join("src.v1 copy/foo.txt")).unwrap(), b"hello");
    #[cfg(unix)]
    {
        assert_eq!(
            fs::read_link(cwd.join("src.v1 copy/link")).unwrap(),
            Path::new("foo.txt")
        );
        entry(
            &mut client,
            cwd,
            "delete",
            json!({"path":"src.v1/link"}),
            true,
        )
        .await;
        assert!(source.is_file());
        assert!(cwd.join("src.v1/link").symlink_metadata().is_err());
    }
    entry(
        &mut client,
        cwd,
        "delete",
        json!({"path":"src.v1 copy"}),
        true,
    )
    .await;
    assert!(!cwd.join("src.v1 copy").exists());
    let rename = entry(
        &mut client,
        cwd,
        "rename",
        json!({"path":"src.v1/foo.txt","name":" plain.txt "}),
        true,
    )
    .await;
    assert_eq!(rename["renamedPath"], "src.v1/plain.txt");
    assert!(!source.exists());
    assert_eq!(fs::read(cwd.join("src.v1/plain.txt")).unwrap(), b"hello");
    git(cwd, &["init", "-q"]);
    git(cwd, &["add", "-f", "--", "src.v1/plain.txt"]);
    entry(
        &mut client,
        cwd,
        "rename",
        json!({"path":"src.v1/plain.txt","name":"tracked.txt"}),
        true,
    )
    .await;
    assert_eq!(git(cwd, &["ls-files", "-z"]), b"src.v1/tracked.txt\0");
    entry(
        &mut client,
        cwd,
        "delete",
        json!({"path":"src.v1/tracked.txt"}),
        true,
    )
    .await;
    assert!(!cwd.join("src.v1/tracked.txt").exists());
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn reject_invalid_names_existing_destinations_and_out_of_scope_paths() {
    let sandbox = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir_in(&sandbox).unwrap();
    let workspace = tempfile::tempdir_in(&sandbox).unwrap();
    let cwd = workspace.path();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    fs::write(cwd.join("source"), "source").unwrap();
    fs::write(cwd.join("existing"), "original").unwrap();
    fs::write(sandbox.path().join("outside"), "outside").unwrap();
    for name in [" ", ".", "..", "a/b", "a\\b", "existing"] {
        entry(
            &mut client,
            cwd,
            "create",
            json!({"parentPath":".","name":name,"kind":"file"}),
            false,
        )
        .await;
        let failed = entry(
            &mut client,
            cwd,
            "rename",
            json!({"path":"source","name":name}),
            false,
        )
        .await;
        assert_eq!(failed.get("renamedPath"), Some(&Value::Null));
    }
    for path in [".", "../outside", "missing"] {
        entry(&mut client, cwd, "duplicate", json!({"path":path}), false).await;
        let failed = entry(
            &mut client,
            cwd,
            "rename",
            json!({"path":path,"name":"other"}),
            false,
        )
        .await;
        if path == "missing" {
            assert_eq!(failed["error"], "File or folder no longer exists");
        }
        entry(&mut client, cwd, "delete", json!({"path":path}), false).await;
    }
    #[cfg(unix)]
    std::os::unix::fs::symlink("..", cwd.join("escape")).unwrap();
    for path in [
        ".",
        "../outside",
        #[cfg(unix)]
        "escape/outside",
    ] {
        let denied = write(
            &mut client,
            cwd,
            json!({"path":path,"content":"overwrite","expectedModifiedAt":"stale"}),
        )
        .await;
        assert_eq!(denied["status"], "error", "{denied}");
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("missing", cwd.join("dangling")).unwrap();
        entry(&mut client, cwd, "delete", json!({"path":"dangling"}), true).await;
        assert!(!cwd.join("dangling").is_symlink());
    }
    for parent in [
        "..",
        "missing",
        "source",
        #[cfg(unix)]
        "escape",
    ] {
        entry(
            &mut client,
            cwd,
            "create",
            json!({"parentPath":parent,"name":"new","kind":"directory"}),
            false,
        )
        .await;
    }
    entry(
        &mut client,
        home.path(),
        "create",
        json!({"parentPath":".","name":"new","kind":"file"}),
        false,
    )
    .await;
    assert_eq!(fs::read(cwd.join("existing")).unwrap(), b"original");
    assert_eq!(
        fs::read(sandbox.path().join("outside")).unwrap(),
        b"outside"
    );
    drop(client);
    daemon.shutdown().await.unwrap();
}

async fn write(client: &mut Client, cwd: &Path, mut args: Value) -> Value {
    args["type"] = json!("fs.file.write.request");
    args["cwd"] = json!(cwd);
    client.request(args, "fs.file.write.response").await["result"].clone()
}

#[tokio::test]
async fn write_checks_versions_encoding_and_size() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let path = cwd.join("text");
    fs::write(&path, "old").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&path, fs::Permissions::from_mode(0o751)).unwrap();
    }
    let read = client
        .request(
            json!({"type":"file_explorer_request","cwd":cwd,"path":"text","mode":"file"}),
            "file_explorer_response",
        )
        .await;
    let original = &read["file"];
    let mut request = json!({"path":"text","content":"新","expectedModifiedAt":"stale"});
    let stale = write(&mut client, cwd, request.clone()).await;
    assert_eq!(stale["status"], "conflict");
    assert_eq!(stale["version"]["status"], "ready");
    assert_eq!(stale["version"]["modifiedAt"], original["modifiedAt"]);
    assert_eq!(stale["version"]["revision"], original["revision"]);
    assert_eq!(fs::read(&path).unwrap(), b"old");
    request["expectedModifiedAt"] = original["modifiedAt"].clone();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink("text", cwd.join("alias")).unwrap();
        request["path"] = json!("alias");
    }
    let written = write(&mut client, cwd, request.clone()).await;
    #[cfg(unix)]
    {
        assert!(cwd.join("alias").is_symlink());
        fs::remove_file(cwd.join("alias")).unwrap();
        request["path"] = json!("text");
    }
    assert_eq!(written["status"], "written", "{written}");
    assert_eq!(written["size"], 3);
    assert_eq!(fs::read_to_string(&path).unwrap(), "新");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(path.metadata().unwrap().permissions().mode() & 0o777, 0o751);
        assert_ne!(written["revision"], original["revision"]);
        request["expectedModifiedAt"] = written["modifiedAt"].clone();
        request["expectedRevision"] = original["revision"].clone();
        assert_eq!(
            write(&mut client, cwd, request.clone()).await["status"],
            "conflict"
        );
        request["expectedModifiedAt"] = json!("stale");
        request["expectedRevision"] = written["revision"].clone();
    }
    #[cfg(not(unix))]
    {
        request["expectedModifiedAt"] = written["modifiedAt"].clone();
    }
    request["contentEncoding"] = json!("base64");
    request["content"] = json!("AP8=");
    let binary = write(&mut client, cwd, request).await;
    assert_eq!(binary["status"], "written", "{binary}");
    assert_eq!(fs::read(&path).unwrap(), [0, 255]);
    let mut text = json!({"path":"text","content":"new","expectedModifiedAt":binary["modifiedAt"]});
    assert_eq!(
        write(&mut client, cwd, text.clone()).await["status"],
        "error"
    );
    fs::remove_file(&path).unwrap();
    let missing = write(&mut client, cwd, text.clone()).await;
    assert_eq!(missing["status"], "conflict");
    assert_eq!(missing["version"]["status"], "missing");
    fs::File::create(&path)
        .unwrap()
        .set_len(1024 * 1024 + 1)
        .unwrap();
    assert_eq!(
        write(&mut client, cwd, text.clone()).await["error"],
        "File is too large to edit"
    );
    fs::write(&path, "small").unwrap();
    text["content"] = json!("x".repeat(1024 * 1024 + 1));
    assert_eq!(
        write(&mut client, cwd, text).await["error"],
        "File is too large to edit"
    );
    assert_eq!(fs::read(&path).unwrap(), b"small");
    assert_eq!(fs::read_dir(cwd).unwrap().count(), 1);
    drop(client);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn workspace_read_denies_mutations() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut reader = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    for mut request in [
        json!({"type":"fs.entry.create.request","parentPath":".","kind":"file","name":"a"}),
        json!({"type":"fs.entry.rename.request","path":"a","name":"b"}),
        json!({"type":"fs.entry.duplicate.request","path":"a"}),
        json!({"type":"fs.entry.delete.request","path":"a"}),
        json!({"type":"fs.file.write.request","path":"a","content":"x","expectedModifiedAt":"now"}),
    ] {
        request["cwd"] = json!(workspace.path());
        let denied = reader.request(request, "rpc_error").await;
        assert_eq!(denied["code"], "access_denied");
    }
    drop(reader);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn list_during_large_duplicate_on_one_socket() {
    let home = tempfile::tempdir().unwrap();
    let workspace = tempfile::tempdir().unwrap();
    let cwd = workspace.path();
    fs::create_dir(cwd.join("tree")).unwrap();
    fs::create_dir(cwd.join("other")).unwrap();
    fs::write(cwd.join("other/marker"), "ok").unwrap();
    for i in 0..2048 {
        fs::write(cwd.join(format!("tree/{i}")), "data").unwrap();
    }
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let started = std::time::Instant::now();
    client
        .send_session(
            json!({"type":"fs.entry.duplicate.request","requestId":"copy","cwd":cwd,"path":"tree"}),
        )
        .await;
    client.send_session(json!({"type":"file_explorer_request","requestId":"list","cwd":cwd,"path":"other","mode":"list"})).await;
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        let (mut copied, mut listed) = (false, false);
        while !copied || !listed {
            let reply = client.next().await;
            let payload = &reply["payload"];
            match payload["requestId"].as_str() {
                Some("copy") => {
                    assert_eq!(reply["type"], "fs.entry.duplicate.response");
                    assert_eq!(payload["success"], true);
                    assert_eq!(payload["duplicatedPath"], "tree copy");
                    copied = true;
                }
                Some("list") => {
                    assert_eq!(reply["type"], "file_explorer_response");
                    assert_eq!(payload["directory"]["entries"][0]["path"], "other/marker");
                    listed = true;
                }
                _ => continue,
            }
            assert!(payload["error"].is_null(), "{reply}");
            eprintln!("{} after {:?}", payload["requestId"], started.elapsed());
        }
    })
    .await
    .expect("both requests should complete");
    assert_eq!(fs::read_dir(cwd.join("tree copy")).unwrap().count(), 2048);
    drop(client);
    daemon.shutdown().await.unwrap();
}
