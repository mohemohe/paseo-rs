use crate::paseo_tools::Fixture;
use serde_json::{Value, json};

async fn call(f: &mut Fixture, name: &str, args: Value) -> Value {
    let result = f.call_tool(&f.id.clone(), name, args).await;
    assert_eq!(result["isError"], false, "{name}: {result}");
    result["structuredContent"].clone()
}

#[tokio::test]
async fn lifecycle_and_live_policy() {
    let mut f = Fixture::new(None).await;
    let caller = f.id.clone();
    let summary=call(&mut f,"create_schedule",json!({"prompt":" check ","cron":"0 0 1 1 *","timezone":"UTC","maxRuns":2,"expiresIn":"2h30m"})).await;
    assert!(summary.get("runs").is_none());
    assert_eq!(summary["prompt"], "check");
    assert_eq!(summary["target"]["config"]["provider"], "claude");
    assert_eq!(summary["target"]["config"]["cwd"], json!(f.cwd.path()));
    assert!(summary["expiresAt"].is_string());
    let id = json!({"id":summary["id"]});
    let listed = f.call_tool(&caller, "list_schedules", json!({})).await;
    assert_eq!(listed["structuredContent"], json!({"schedules":[summary]}));
    assert!(
        listed["content"][0]["text"]
            .as_str()
            .unwrap()
            .starts_with("schedules_count=1\n\n")
    );
    assert_eq!(
        call(&mut f, "inspect_schedule", id.clone()).await["runs"],
        json!([])
    );
    for (action, status) in [("pause_schedule", "paused"), ("resume_schedule", "active")] {
        assert_eq!(
            call(&mut f, action, id.clone()).await,
            json!({"success":true})
        );
        assert_eq!(
            call(&mut f, "inspect_schedule", id.clone()).await["status"],
            status
        );
    }
    let changed=call(&mut f,"update_schedule",json!({"id":summary["id"],"name":"later","cron":"0 0 2 1 *","provider":"claude/sonnet","mode":"default","archiveOnFinish":false})).await;
    assert_eq!(changed["name"], "later");
    assert_eq!(changed["cadence"]["expression"], "0 0 2 1 *");
    assert_eq!(changed["target"]["config"]["model"], "sonnet");
    assert_eq!(changed["target"]["config"]["archiveOnFinish"], false);
    assert_eq!(changed["expiresAt"], summary["expiresAt"]);
    for args in [
        json!({"id":summary["id"],"timezone":"UTC"}),
        json!({"id":summary["id"],"expiresIn":"5m","clearExpires":true}),
        json!({"id":summary["id"],"provider":"claude/sonnet","model":null}),
    ] {
        assert_eq!(
            f.call_tool(&caller, "update_schedule", args).await["isError"],
            true
        );
    }
    let cleared=call(&mut f,"update_schedule",json!({"id":summary["id"],"name":null,"model":null,"mode":null,"maxRuns":null,"clearExpires":true,"every":"24h"})).await;
    for field in ["name", "maxRuns", "expiresAt"] {
        assert_eq!(cleared.get(field), Some(&Value::Null));
    }
    for field in ["modeId", "model"] {
        assert!(cleared["target"]["config"].get(field).is_none());
    }
    assert_eq!(cleared["cadence"]["expression"], "0 0 * * *");
    assert_eq!(
        call(&mut f, "schedule_logs", id.clone()).await,
        json!({"runs":[]})
    );
    assert_eq!(
        call(&mut f, "delete_schedule", id).await,
        json!({"success":true})
    );
    assert_eq!(
        call(&mut f, "list_schedules", json!({})).await,
        json!({"schedules":[]})
    );
    assert_eq!(
        f.call_tool(
            &caller,
            "create_schedule",
            json!({"prompt":"test","cron":"invalid"})
        )
        .await["isError"],
        true
    );
    f.set_config(json!({"tools":{"groups":{"schedules":false}}}))
        .await;
    assert_eq!(
        f.call_tool(&caller, "list_schedules", json!({})).await["code"],
        -32602
    );
    f.shutdown().await;
}

#[tokio::test]
async fn heartbeat_is_private_to_caller() {
    let mut f = Fixture::new(None).await;
    let other = f.create_agent().await;
    let caller = f.id.clone();
    let heartbeat = call(
        &mut f,
        "create_heartbeat",
        json!({"prompt":"ping","cron":"0 0 1 1 *","expiresIn":3600,"agentId":other}),
    )
    .await;
    assert_eq!(
        heartbeat["target"],
        json!({"type":"agent","agentId":caller})
    );
    let id = json!({"id":heartbeat["id"]});
    assert_eq!(
        call(&mut f, "list_schedules", json!({})).await,
        json!({"schedules":[]})
    );
    for name in [
        "inspect_schedule",
        "pause_schedule",
        "resume_schedule",
        "update_schedule",
        "schedule_logs",
        "run_schedule_once",
        "delete_schedule",
    ] {
        assert_eq!(
            f.call_tool(&caller, name, id.clone()).await["isError"],
            true,
            "{name}"
        );
    }
    assert_eq!(
        f.call_tool(&other, "delete_heartbeat", id.clone()).await["isError"],
        true
    );
    assert_eq!(
        call(&mut f, "delete_heartbeat", id).await,
        json!({"success":true})
    );
    f.shutdown().await;
}

#[tokio::test]
async fn manual_run_is_logged() {
    let mut f = Fixture::new(Some(
        json!({"agents":{"providers":{"claude":{"env":{"PASEO_FAKE_CLAUDE_SCRIPT":"stream"}}}}}),
    ))
    .await;
    let cwd = tempfile::tempdir().unwrap();
    let summary = call(
        &mut f,
        "create_schedule",
        json!({"name":"daily","prompt":"Write a report","cwd":cwd.path(),"cron":"0 0 1 1 *"}),
    )
    .await;
    let id = json!({"id":summary["id"]});
    let record = call(&mut f, "run_schedule_once", id.clone()).await;
    assert_eq!(record["runs"][0]["status"], "succeeded", "{record}");
    assert_eq!(record["cadence"], summary["cadence"]);
    call(&mut f, "pause_schedule", id.clone()).await;
    let updated = call(
        &mut f,
        "create_schedule",
        json!({
            "name":" daily ","prompt":"New report","cwd":cwd.path(),"cron":"0 0 2 1 *",
            "archiveOnFinish":false
        }),
    )
    .await;
    assert_eq!(updated["id"], summary["id"]);
    assert_eq!(updated["createdAt"], summary["createdAt"]);
    assert_eq!(updated["lastRunAt"], record["lastRunAt"]);
    assert_eq!(updated["prompt"], "New report");
    assert_eq!(updated["cadence"]["expression"], "0 0 2 1 *");
    assert_eq!(updated["target"]["config"]["archiveOnFinish"], false);
    assert_eq!(updated["status"], "active");
    assert!(updated["pausedAt"].is_null());
    assert_eq!(
        call(&mut f, "list_schedules", json!({})).await["schedules"],
        json!([updated])
    );
    assert_eq!(
        call(&mut f, "schedule_logs", id).await["runs"],
        record["runs"]
    );
    f.shutdown().await;
}

#[tokio::test]
async fn named_heartbeat_refreshes_in_place() {
    let mut f = Fixture::new(None).await;
    let first = call(
        &mut f,
        "create_heartbeat",
        json!({
            "name":"ping","prompt":"before","cron":"0 0 1 1 *","timezone":"Asia/Tokyo",
            "maxRuns":3,"expiresIn":"2h"
        }),
    )
    .await;
    let updated = call(
        &mut f,
        "create_heartbeat",
        json!({
            "name":"ping","prompt":"after","cron":"0 0 2 1 *"
        }),
    )
    .await;
    assert_eq!(updated["id"], first["id"]);
    assert_eq!(updated["prompt"], "after");
    assert_eq!(updated["cadence"]["timezone"], "Asia/Tokyo");
    assert_eq!(updated["cadence"]["expression"], "0 0 2 1 *");
    assert_ne!(updated["nextRunAt"], first["nextRunAt"]);
    assert!(updated["maxRuns"].is_null());
    assert!(updated["expiresAt"].is_null());
    let all = f
        .client
        .request(json!({"type":"schedule/list"}), "schedule/list/response")
        .await;
    assert_eq!(all["schedules"], json!([updated]));
    f.shutdown().await;
}
