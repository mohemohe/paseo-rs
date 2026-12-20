use crate::workspace_rpc::{Client, start};
use serde_json::{Value, json};

const OUTPUT: u8 = 0x01;
const INPUT: u8 = 0x02;
const RESTORE: u8 = 0x05;
const REPLAY_BEGIN: u8 = 0x06;
const REPLAY_DATA: u8 = 0x07;
const REPLAY_END: u8 = 0x08;

async fn workspace(client: &mut Client, dir: &std::path::Path) -> Value {
    let created = client
        .request(
            json!({"type":"workspace.create.request","source":{"kind":"directory","path":dir}}),
            "workspace.create.response",
        )
        .await;
    created["workspace"]["id"].clone()
}

async fn create_shell(client: &mut Client, dir: &std::path::Path, workspace: &Value) -> Value {
    let created = client
        .request(
            json!({"type":"create_terminal_request","cwd":dir,"workspaceId":workspace,"command":"/bin/sh"}),
            "create_terminal_response",
        )
        .await;
    assert_eq!(created["error"], Value::Null, "{created}");
    created["terminal"].clone()
}

/// Reads binary frames for `slot` until `done` accepts the accumulated output.
async fn read_output(client: &mut Client, slot: u8, done: impl Fn(&str) -> bool) -> String {
    let mut output = Vec::new();
    loop {
        let frame = client.binary().await;
        if frame[0] == OUTPUT && frame[1] == slot {
            output.extend_from_slice(&frame[2..]);
            let text = String::from_utf8_lossy(&output).into_owned();
            if done(&text) {
                return text;
            }
        }
    }
}

#[tokio::test]
async fn terminal_stream_roundtrip() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let daemon = start(home.path()).await;
    let (mut client, info) = Client::connect_with_capabilities(
        &daemon,
        None,
        Some(json!({"owned_subscriptions":true,"terminal_chunked_replay":true})),
    )
    .await;
    for feature in [
        "terminalCollection",
        "workspaceTerminals",
        "terminal-restore-modes",
        "terminal-input-mode-replay",
        "terminal-size-ownership",
        "terminal-palette-ownership",
    ] {
        assert_eq!(info["features"][feature], true, "{info}");
    }
    let workspace = workspace(&mut client, &cwd).await;

    let initial = client
        .request(
            json!({"type":"subscribe_terminals_request","workspaceId":workspace}),
            "terminals_changed",
        )
        .await;
    assert_eq!(initial["terminals"], json!([]), "{initial}");

    let terminal = create_shell(&mut client, &cwd, &workspace).await;
    let id = terminal["id"].as_str().unwrap().to_owned();
    assert_eq!(terminal["name"], "Terminal 1", "{terminal}");
    assert_eq!(terminal["workspaceId"], workspace, "{terminal}");
    let changed = client.event("terminals_changed").await;
    assert_eq!(changed["terminals"][0]["id"], id, "{changed}");

    // A missing restore means a full snapshot, chunked for capable clients.
    let subscribed = client
        .request(
            json!({"type":"subscribe_terminal_request","terminalId":id}),
            "subscribe_terminal_response",
        )
        .await;
    assert_eq!(subscribed["error"], Value::Null, "{subscribed}");
    let slot = u8::try_from(subscribed["slot"].as_u64().unwrap()).unwrap();
    let begin = client.binary().await;
    assert_eq!(&begin[..2], &[REPLAY_BEGIN, slot]);
    let metadata: Value = serde_json::from_slice(&begin[2..]).unwrap();
    assert_eq!(
        (metadata["rows"].as_u64(), metadata["cols"].as_u64()),
        (Some(24), Some(80))
    );
    loop {
        let frame = client.binary().await;
        assert_eq!(frame[1], slot);
        match frame[0] {
            REPLAY_DATA => {}
            REPLAY_END => break,
            other => panic!("unexpected opcode {other}"),
        }
    }

    let mut input = vec![INPUT, slot];
    input.extend_from_slice(b"echo hel''lo\r");
    client.send_binary(input).await;
    read_output(&mut client, slot, |text| text.contains("hello")).await;

    // JSON input reaches the same PTY.
    client
        .send_session(json!({"type":"terminal_input","terminalId":id,"message":{"type":"input","data":"echo wor''ld\r"}}))
        .await;
    read_output(&mut client, slot, |text| text.contains("world")).await;

    // A client without chunked replay gets one restore frame with the screen.
    let mut late = Client::connect(&daemon, None).await;
    let other = late
        .request(
            json!({"type":"subscribe_terminal_request","terminalId":id}),
            "subscribe_terminal_response",
        )
        .await;
    let late_slot = u8::try_from(other["slot"].as_u64().unwrap()).unwrap();
    let restore = late.binary().await;
    assert_eq!(&restore[..2], &[RESTORE, late_slot]);
    assert!(String::from_utf8_lossy(&restore[2..]).contains("hello"));

    let captured = client
        .request(
            json!({"type":"capture_terminal_request","terminalId":id,"stripAnsi":true}),
            "capture_terminal_response",
        )
        .await;
    let lines = captured["lines"].as_array().unwrap();
    assert!(lines.iter().any(|line| line == "hello"), "{captured}");

    let renamed = client
        .request(
            json!({"type":"terminal.rename.request","terminalId":id,"title":"  build  "}),
            "terminal.rename.response",
        )
        .await;
    assert_eq!(renamed["success"], true, "{renamed}");
    let listed = client
        .request(
            json!({"type":"list_terminals_request","workspaceId":workspace}),
            "list_terminals_response",
        )
        .await;
    assert_eq!(listed["terminals"][0]["title"], "build", "{listed}");

    let killed = client
        .request(
            json!({"type":"kill_terminal_request","terminalId":id}),
            "kill_terminal_response",
        )
        .await;
    assert_eq!(killed["success"], true, "{killed}");
    let exit = client.event("terminal_stream_exit").await;
    assert_eq!(exit["terminalId"], id, "{exit}");
    let exit = late.event("terminal_stream_exit").await;
    assert_eq!(exit["terminalId"], id, "{exit}");
    loop {
        let changed = client.event("terminals_changed").await;
        if changed["terminals"] == json!([]) {
            break;
        }
    }
}

#[tokio::test]
async fn archive_kills_workspace_terminals() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let workspace = workspace(&mut client, &cwd).await;
    let terminal = create_shell(&mut client, &cwd, &workspace).await;
    let subscribed = client
        .request(
            json!({"type":"subscribe_terminal_request","terminalId":terminal["id"],"restore":{"mode":"live"}}),
            "subscribe_terminal_response",
        )
        .await;
    assert_eq!(subscribed["error"], Value::Null, "{subscribed}");

    let rejected = client
        .request(
            json!({"type":"create_terminal_request","cwd":cwd,"agentId":"agent-1"}),
            "create_terminal_response",
        )
        .await;
    assert!(
        rejected["error"]
            .as_str()
            .unwrap()
            .contains("Agent-backed terminals are no longer supported"),
        "{rejected}"
    );

    let archived = client
        .request(
            json!({"type":"archive_workspace_request","workspaceId":workspace}),
            "archive_workspace_response",
        )
        .await;
    assert!(archived["archivedAt"].is_string(), "{archived}");
    let exit = client.event("terminal_stream_exit").await;
    assert_eq!(exit["terminalId"], terminal["id"], "{exit}");
    let listed = client
        .request(
            json!({"type":"list_terminals_request"}),
            "list_terminals_response",
        )
        .await;
    assert_eq!(listed["terminals"], json!([]), "{listed}");
}

#[tokio::test]
async fn create_missing_cwd_and_palette_ownership_and_live_preamble() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().canonicalize().unwrap();
    let missing = cwd.join("does-not-exist");
    let daemon = start(home.path()).await;
    let mut owner = Client::connect(&daemon, None).await;
    let mut other = Client::connect(&daemon, None).await;
    let workspace = workspace(&mut owner, &cwd).await;

    let bad = owner
        .request(
            json!({"type":"create_terminal_request","cwd":missing,"workspaceId":workspace}),
            "create_terminal_response",
        )
        .await;
    assert!(
        bad["error"]
            .as_str()
            .is_some_and(|e| e.contains("Directory does not exist")),
        "{bad}"
    );

    let created = owner
        .request(
            json!({
                "type":"create_terminal_request",
                "cwd":cwd,
                "workspaceId":workspace,
                "command":"/bin/sh",
                "defaultColors":{"foreground":"#e6e6e6","background":"#0b0b0b"}
            }),
            "create_terminal_response",
        )
        .await;
    assert_eq!(created["error"], Value::Null, "{created}");
    let id = created["terminal"]["id"].as_str().unwrap().to_owned();

    // Non-owner update must not overwrite owner's palette.
    other
        .send_session(json!({
            "type":"terminal_input",
            "terminalId":id,
            "message":{
                "type":"palette",
                "defaultColors":{"foreground":"#000000","background":"#ffffff"},
                "intent":"update"
            }
        }))
        .await;
    let sub1 = owner
        .request(
            json!({"type":"subscribe_terminal_request","terminalId":id,"restore":{"mode":"visible-snapshot"}}),
            "subscribe_terminal_response",
        )
        .await;
    let slot1 = u8::try_from(sub1["slot"].as_u64().unwrap()).unwrap();
    let _restore = owner.binary().await;
    owner
        .send_session(json!({
            "type":"terminal_input",
            "terminalId":id,
            "message":{"type":"input","data":"printf '\\033[?2004hRE'\"\"'ADY\\r\\n'\r"}
        }))
        .await;
    read_output(&mut owner, slot1, |text| {
        text.contains("\x1b[?2004h") && text.contains("READY")
    })
    .await;

    // Live-only attach sends an input-mode preamble with bracketed paste enabled.
    let sub2 = other
        .request(
            json!({"type":"subscribe_terminal_request","terminalId":id,"restore":{"mode":"live"}}),
            "subscribe_terminal_response",
        )
        .await;
    let slot2 = u8::try_from(sub2["slot"].as_u64().unwrap()).unwrap();
    let preamble = other.binary().await;
    assert_eq!(&preamble[..2], &[OUTPUT, slot2]);
    let preamble_text = String::from_utf8_lossy(&preamble[2..]);
    assert!(
        preamble_text.contains("\x1b[?2004h"),
        "expected bracketed paste preamble, got {preamble_text:?}"
    );

    owner
        .request(
            json!({"type":"kill_terminal_request","terminalId":id}),
            "kill_terminal_response",
        )
        .await;
}
