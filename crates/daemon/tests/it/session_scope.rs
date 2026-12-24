//! Sessions that reach only a part of the daemon.
use crate::workspace_rpc::{Client, start};
use paseo_daemon::DaemonHandle;
use serde_json::{Value, json};
use std::fs;
use tokio_tungstenite::connect_async;

async fn connect(daemon: &DaemonHandle, client_id: &str) -> Client {
    let url = format!("ws://{}/ws", daemon.local_addr());
    let (socket, _) = connect_async(url).await.unwrap();
    let capabilities = Some(json!({"owned_subscriptions":true}));
    Client::hello(socket, client_id.to_owned(), None, capabilities)
        .await
        .0
}

/// The IDs of what a request lists.
async fn list(client: &mut Client, request: Value, response: &str, at: [&str; 2]) -> Vec<String> {
    let reply = client.request(request, response).await;
    let entries = reply[at[0]].as_array().unwrap_or_else(|| panic!("{reply}"));
    entries
        .iter()
        .map(|entry| entry[at[1]].as_str().unwrap().to_owned())
        .collect()
}

async fn denied(client: &mut Client, request: Value) {
    let reply = client.request(request.clone(), "rpc_error").await;
    assert_eq!(reply["code"], "access_denied", "{request} {reply}");
}

#[tokio::test]
async fn a_scope_hides_the_rest_of_the_daemon() {
    let home = tempfile::tempdir().unwrap();
    let work = tempfile::tempdir().unwrap();
    let work = work.path().canonicalize().unwrap();
    let daemon = start(home.path()).await;
    let mut owner = connect(&daemon, "owner").await;
    let mut ids = Vec::new();
    for name in ["a", "b"] {
        let dir = work.join(name);
        fs::create_dir(&dir).unwrap();
        fs::write(dir.join("file.txt"), name).unwrap();
        let add = json!({"type":"project.add.request","cwd":dir});
        let project = owner.request(add, "project.add.response").await["project"]["projectId"]
            .as_str()
            .unwrap()
            .to_owned();
        let create = json!({"type":"workspace.create.request",
            "source":{"kind":"directory","path":dir,"projectId":project}});
        let created = owner.request(create, "workspace.create.response").await;
        let workspace = created["workspace"]["id"].as_str().unwrap().to_owned();
        let create = json!({"type":"create_terminal_request","cwd":dir,"workspaceId":workspace});
        let created = owner.request(create, "create_terminal_response").await;
        let terminal = created["terminal"]["id"].as_str().unwrap().to_owned();
        let create = json!({"type":"schedule/create","prompt":"work","runOnCreate":false,
            "cadence":{"type":"every","everyMs":3_600_000},
            "target":{"type":"new-agent","config":{"provider":"claude","cwd":dir}}});
        let created = owner.request(create, "schedule/create/response").await;
        let schedule = created["schedule"]["id"].as_str().unwrap().to_owned();
        ids.push([project, workspace, terminal, schedule]);
    }
    let (a, b) = (work.join("a"), work.join("b"));

    let mut guest = connect(&daemon, "guest").await;
    let mut slots = Vec::new();
    for [_, _, terminal, _] in &ids {
        let subscribe = json!({"type":"subscribe_terminal_request","terminalId":terminal});
        let opened = guest
            .request(subscribe, "subscribe_terminal_response")
            .await;
        slots.push(u8::try_from(opened["slot"].as_u64().unwrap()).unwrap());
    }
    let mut files = Vec::new();
    for path in [&a, &b] {
        let subscribe = json!({"type":"fs.file.subscribe.request","cwd":path,"path":"file.txt"});
        let opened = guest.request(subscribe, "fs.file.subscribe.response").await;
        files.push(opened["subscriptionId"].clone());
    }
    let sessions = json!({"type":"daemon.clients.list.request"});
    let sessions = guest
        .request(sessions, "daemon.clients.list.response")
        .await;
    let sessions = sessions["sessions"].as_array().unwrap();
    let own = sessions.iter().find(|own| own["isCurrentSession"] == true);
    let session = own.unwrap()["sessionId"].clone();
    let limit = json!({"type":"access.session.set_scope.request","sessionId":session,
        "scope":{"pathPrefixes":[a.join("nested/.."), a]}});
    let set = owner
        .request(limit, "access.session.set_scope.response")
        .await;
    assert_eq!(set["updated"], true, "{set}");
    assert_eq!(set["scope"], json!({"pathPrefixes":[a]}), "{set}");

    // The connection stays. What it opened before is gone if it is out of the scope.
    for _ in 0..2 {
        guest.request(json!({"type":"ping"}), "pong").await;
    }
    for ([_, _, terminal, _], data) in ids.iter().zip(["echo sho''wn\r", "echo hid''den\r"]).rev() {
        let message = json!({"type":"input","data":data});
        let input = json!({"type":"terminal_input","terminalId":terminal,"message":message});
        owner.send_session(input).await;
    }
    let mut shown = Vec::new();
    while !String::from_utf8_lossy(&shown).contains("shown") {
        let frame = guest.binary().await;
        if frame[1] == slots[0] {
            shown.extend_from_slice(&frame[2..]);
        } else {
            assert!(!String::from_utf8_lossy(&frame[2..]).contains("hidden"));
        }
    }
    let lists = [
        (
            "project.list.request",
            "project.list.response",
            ["projects", "projectId"],
        ),
        (
            "fetch_workspaces_request",
            "fetch_workspaces_response",
            ["entries", "id"],
        ),
        (
            "list_terminals_request",
            "list_terminals_response",
            ["terminals", "id"],
        ),
        (
            "schedule/list",
            "schedule/list/response",
            ["schedules", "id"],
        ),
    ];
    for (index, (request, response, at)) in lists.into_iter().enumerate() {
        let request = json!({"type": request});
        let all = list(&mut owner, request.clone(), response, at).await;
        assert_eq!(all.len(), 2, "{request} {all:?}");
        let seen = list(&mut guest, request, response, at).await;
        assert_eq!(seen, [ids[0][index].as_str()]);
    }
    let read = |cwd: &std::path::Path, path: &str| json!({"type":"file_explorer_request","cwd":cwd,"path":path,"mode":"file"});
    let file = guest
        .request(read(&a, "file.txt"), "file_explorer_response")
        .await;
    assert_eq!(file["error"], Value::Null, "{file}");
    for request in [
        read(&b, "file.txt"),
        read(&a, "../b/file.txt"),
        json!({"type":"fetch_workspace_request","workspaceId":ids[1][1]}),
        json!({"type":"project.rename.request","projectId":ids[1][0],"customName":"x"}),
        json!({"type":"kill_terminal_request","terminalId":ids[1][2]}),
        json!({"type":"schedule/pause","scheduleId":ids[1][3]}),
        json!({"type":"workspace.create.request","source":{"kind":"directory","path":b}}),
        json!({"type":"workspace.create.request","source":{"kind":"managed_directory"}}),
        json!({"type":"fetch_agent_request","agentId":"unknown"}),
        json!({"type":"file.upload.request","fileName":"x.txt","mimeType":"text/plain","size":1,
            "modifiedAt":"2026-01-01T00:00:00.000Z"}),
    ] {
        denied(&mut guest, request).await;
    }

    // It hears of its own workspace only.
    let observe = json!({"type":"fetch_workspaces_request","subscribe":{}});
    guest.request(observe, "fetch_workspaces_response").await;
    for (workspace, title) in [(&ids[1][1], "hidden"), (&ids[0][1], "shown")] {
        let rename = json!({"type":"workspace.title.set.request","workspaceId":workspace,
            "title":title});
        owner.request(rename, "workspace.title.set.response").await;
    }
    loop {
        let update = guest.event("workspace_update").await;
        let workspace = &update["workspace"];
        assert_eq!(workspace["id"], ids[0][1].as_str(), "{update}");
        if workspace["title"] == "shown" {
            break;
        }
    }

    // It may watch the terminals of every directory, and hears of its own.
    let watch = json!({"type":"subscribe_terminals_request"});
    let changed = guest.request(watch, "terminals_changed").await;
    let terminals = changed["terminals"].as_array().unwrap();
    assert_eq!(terminals.len(), 1, "{changed}");
    assert_eq!(terminals[0]["id"], ids[0][2].as_str());

    // Lifting it gives everything back.
    let lift = json!({"type":"access.session.set_scope.request","sessionId":session,"scope":null});
    owner
        .request(lift, "access.session.set_scope.response")
        .await;
    // Except for the subscriptions that ended.
    for path in [&b, &a] {
        fs::write(path.join("file.txt"), "changed").unwrap();
    }
    let update = guest.event("fs.file.update").await;
    assert_eq!(update["subscriptionId"], files[0], "{update}");
    let (request, response, at) = lists[1];
    let seen = list(&mut guest, json!({"type": request}), response, at).await;
    assert_eq!(seen.len(), 2);
    drop((owner, guest));
    daemon.shutdown().await.unwrap();
}
