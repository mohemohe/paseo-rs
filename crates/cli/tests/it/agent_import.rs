use crate::binary;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use tokio::{
    net::TcpListener,
    process::Command,
    time::{Duration, timeout},
};
use tokio_tungstenite::tungstenite::Message;

fn status(payload: Value) -> Message {
    Message::text(
        json!({"type":"session","message":{"type":"status","payload":payload}}).to_string(),
    )
}

#[tokio::test]
async fn import_and_agent_import() {
    for nested in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        paseo_core::acquire_pid_lock(
            home.path(),
            Some(&listener.local_addr().unwrap().to_string()),
            Some(u64::from(std::process::id())),
        )
        .unwrap();
        let mut cmd = Command::new(binary::paseo_rs());
        cmd.current_dir(home.path())
            .arg("--home")
            .arg(home.path())
            .arg("--json")
            .env_remove("PASEO_HOST")
            .env_remove("PASEO_HOME")
            .kill_on_drop(true);
        if nested {
            cmd.args([
                "agent",
                "import",
                "--cwd",
                " relative ",
                "--label",
                " team =a=b",
                "--label",
                "foo=bar",
            ]);
        } else {
            cmd.arg("import");
        }
        cmd.args(["--provider", " claude ", " thread "]);
        let host = async {
            let (stream, _) = listener.accept().await.unwrap();
            let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
            let read =
                |frame: Message| serde_json::from_str::<Value>(frame.to_text().unwrap()).unwrap();
            assert_eq!(read(ws.next().await.unwrap().unwrap())["type"], "hello");
            ws.send(status(json!({"status":"server_info","serverId":"fake","hostname":"fake","version":"0.20.3"}))).await.unwrap();
            let frame = read(ws.next().await.unwrap().unwrap());
            let request = &frame["message"];
            let id = request["requestId"].as_str().unwrap();
            assert!(!id.is_empty());
            let mut expected = json!({"type":"import_agent_request","requestId":id,"provider":"claude","sessionId":"thread","cwd":home.path().canonicalize().unwrap()});
            if nested {
                expected["cwd"] = json!("relative");
                expected["labels"] = json!({"team":"a=b","foo":"bar"});
            }
            assert_eq!(request, &expected);
            ws.send(status(
                json!({"status":"agent_create_failed","requestId":"unrelated","error":"ignore"}),
            ))
            .await
            .unwrap();
            let agent = json!({
                "id":"agt_1","provider":"claude","cwd":"/repo","model":null,
                "createdAt":"2026-01-01T00:00:00.000Z","updatedAt":"2026-01-01T00:00:00.000Z",
                "lastUserMessageAt":null,"status":if nested {"running"} else {"idle"},
                "capabilities":{
                    "supportsStreaming":true,"supportsSessionPersistence":true,
                    "supportsDynamicModes":true,"supportsMcpServers":true,
                    "supportsReasoningStream":true,"supportsToolInvocations":true
                },
                "currentModeId":null,"availableModes":[],"pendingPermissions":[],
                "persistence":null,"title":"Imported"
            });
            ws.send(status(
                json!({"status":"agent_resumed","requestId":id,"agentId":"agt_1","agent":agent}),
            ))
            .await
            .unwrap();
        };
        let output = cmd.output();
        tokio::pin!(output);
        let out = timeout(Duration::from_secs(15), async {
            tokio::select! {
                () = host => output.await,
                result = &mut output => result,
            }
        })
        .await
        .unwrap();
        let out = out.unwrap();
        assert!(out.status.success(), "{out:?}");
        assert_eq!(
            serde_json::from_slice::<Value>(&out.stdout).unwrap(),
            json!({
                "agentId":"agt_1","status":if nested {"running"} else {"created"},"provider":"claude","cwd":"/repo","title":"Imported"
            })
        );
    }
}

#[tokio::test]
async fn import_uses_normal_hello_timeout() {
    let home = tempfile::tempdir().unwrap();
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let mut cmd = Command::new(binary::paseo_rs());
    cmd.current_dir(home.path())
        .env("PASEO_HOME", home.path())
        .env_remove("PASEO_HOST")
        .args([
            "--host",
            &listener.local_addr().unwrap().to_string(),
            "--json",
            "agent",
            "import",
            "--provider",
            "claude",
            "thread",
        ])
        .kill_on_drop(true);
    let stall = async {
        let (stream, _) = listener.accept().await.unwrap();
        let mut ws = tokio_tungstenite::accept_async(stream).await.unwrap();
        let hello = ws.next().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(hello.to_text().unwrap()).unwrap()["type"],
            "hello"
        );
        let _ = ws.next().await;
    };
    let started = tokio::time::Instant::now();
    let (output, ()) = timeout(Duration::from_secs(40), async {
        tokio::join!(cmd.output(), stall)
    })
    .await
    .unwrap();
    let output = output.unwrap();
    assert!(!output.status.success());
    assert!(started.elapsed() >= paseo_client::DEFAULT_REQUEST_TIMEOUT);
    let error: Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["message"], "timed out connecting to daemon");
}
