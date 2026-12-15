#[allow(dead_code)]
#[path = "support/workspace_rpc.rs"]
mod workspace_rpc;

use serde_json::{Value, json};
use workspace_rpc::{Client, start};

struct Clients {
    reader: Client,
    manager: Client,
}

impl Clients {
    async fn call(&mut self, op: &str, mut request: Value) -> Value {
        let kind = format!("schedule/{op}");
        request["type"] = json!(kind);
        let denied = self.reader.request(request.clone(), "rpc_error").await;
        assert_eq!(denied["requestType"], kind);
        assert_eq!(denied["code"], "access_denied");
        let result = self
            .manager
            .request(request, &format!("{kind}/response"))
            .await;
        assert_eq!(result.get("error"), Some(&Value::Null), "{result}");
        result
    }
}

#[tokio::test]
async fn schedule_rpcs_permissions_and_persistence() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut clients = Clients {
        reader: Client::connect(&daemon, Some(json!(["workspace.read"]))).await,
        manager: Client::connect(&daemon, Some(json!(["automation.manage"]))).await,
    };
    let agent = uuid::Uuid::new_v4().to_string();
    let created = clients
        .call(
            "create",
            json!({
                "prompt":"  report  ", "name":"  daily ",
                "target":{"type":"self","agentId":agent},
                "cadence":{"type":"every","everyMs":86400000},
                "runOnCreate":false
            }),
        )
        .await;
    let summary = &created["schedule"];
    let id = summary["id"].as_str().unwrap();
    assert_eq!(id.len(), 8);
    assert!(
        id.bytes()
            .all(|b| b.is_ascii_digit() || matches!(b, b'a'..=b'f'))
    );
    assert_eq!(summary["target"], json!({"type":"agent","agentId":agent}));
    assert_eq!(summary["name"], "daily");
    assert_eq!(summary["prompt"], "report");
    assert!(summary.get("runs").is_none());
    assert_eq!(
        clients.call("list", json!({})).await["schedules"],
        json!([summary])
    );

    let key = json!({"scheduleId":id});
    let path = home.path().join("schedules").join(format!("{id}.json"));
    let read_record = || serde_json::from_slice::<Value>(&std::fs::read(&path).unwrap()).unwrap();
    let initial = read_record();
    for field in ["lastRunAt", "pausedAt", "expiresAt", "maxRuns"] {
        assert_eq!(initial.get(field), Some(&Value::Null), "{field}");
    }
    assert_eq!(initial["runs"], json!([]));
    assert_eq!(
        initial["cadence"],
        json!({"type":"every","everyMs":86400000})
    );
    assert_eq!(
        clients.call("inspect", key.clone()).await["schedule"],
        initial
    );

    let paused = clients.call("pause", key.clone()).await;
    assert_eq!(paused["schedule"]["status"], "paused");
    assert_eq!(paused["schedule"].get("nextRunAt"), Some(&Value::Null));
    let updated = clients
        .call(
            "update",
            json!({"scheduleId":id,"name":null,"prompt":" revised "}),
        )
        .await;
    assert_eq!(updated["schedule"].get("name"), Some(&Value::Null));
    assert_eq!(updated["schedule"]["prompt"], "revised");
    assert_eq!(updated["schedule"]["runs"], json!([]));
    let resumed = clients.call("resume", key.clone()).await;
    assert_eq!(resumed["schedule"]["status"], "active");
    assert!(resumed["schedule"]["nextRunAt"].is_string());

    // The target does not exist. Execution failure belongs in the run history.
    let once = clients.call("run-once", key.clone()).await;
    assert_eq!(once["schedule"], read_record());
    let runs = &once["schedule"]["runs"];
    assert_eq!(runs.as_array().unwrap().len(), 1);
    assert_eq!(runs[0]["status"], "failed");
    assert!(runs[0]["error"].is_string());
    assert!(runs[0]["endedAt"].is_string());
    assert_eq!(&clients.call("logs", key.clone()).await["runs"], runs);

    assert_eq!(clients.call("delete", key).await["scheduleId"], id);
    assert!(!path.exists());
    let missing = clients
        .manager
        .request(
            json!({"type":"schedule/inspect","scheduleId":id}),
            "rpc_error",
        )
        .await;
    assert_eq!(missing["requestType"], "schedule/inspect");
    assert_eq!(missing["code"], "schedule_request_failed");
    assert_eq!(missing["error"], format!("Schedule not found: {id}"));
    daemon.shutdown().await.unwrap();
}
