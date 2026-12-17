//! Rewind through the daemon protocol, with a real on-disk fake Claude transcript.

use crate::fake_claude;
use std::{fs, path::Path};

use crate::workspace_rpc::{Client, start};
use paseo_agent::CLAUDE_REWIND_CAPABILITIES;
use paseo_core::{
    database::open_paseo_database,
    timeline::{TIMELINE_SCHEMA, TimelineScope, create_sqlite_timeline_backend},
};
use paseo_daemon::DaemonHandle;
use serde_json::{Value, json};

trait RewindClient {
    async fn modern(daemon: &DaemonHandle) -> Self;
    async fn subscribe(&mut self, id: &str) -> Value;
    async fn turn(&mut self, id: &str, prompt: &str);
    async fn history(&mut self, id: &str, projection: &str) -> Value;
    async fn rewind(&mut self, id: &str, prompt: &str, mode: &str, ok: bool);
}

impl RewindClient for Client {
    async fn modern(daemon: &DaemonHandle) -> Self {
        let (client, info) = Self::connect_with_capabilities(
            daemon,
            None,
            Some(json!({"owned_subscriptions":true,"timeline_rewind_operations":true})),
        )
        .await;
        for feature in ["rewind", "timelineRewindOperations"] {
            assert_eq!(info["features"][feature], true, "{info}");
        }
        client
    }

    async fn subscribe(&mut self, id: &str) -> Value {
        let response = self
            .request(
                json!({"type":"agent.timeline.set_subscription.request","agentIds":[id]}),
                "agent.timeline.set_subscription.response",
            )
            .await;
        assert!(response["subscriptionId"].is_string(), "{response}");
        response["subscriptionId"].clone()
    }

    async fn turn(&mut self, id: &str, prompt: &str) {
        let accepted = self.request(
            json!({"type":"send_agent_message_request","agentId":id,"messageId":prompt,"text":prompt}),
            "send_agent_message_response",
        ).await;
        assert_eq!(accepted["accepted"], true, "{accepted}");
        loop {
            let stream = self.event("agent_stream").await;
            match stream["event"]["type"].as_str() {
                Some("turn_completed") => break,
                Some("turn_failed" | "turn_canceled") => panic!("{stream}"),
                _ => {}
            }
        }
    }

    async fn history(&mut self, id: &str, projection: &str) -> Value {
        let page = self.request(
            json!({"type":"fetch_agent_timeline_request","agentId":id,"limit":0,"projection":projection}),
            "fetch_agent_timeline_response",
        ).await;
        assert_eq!(page["error"], Value::Null, "{page}");
        page
    }

    async fn rewind(&mut self, id: &str, prompt: &str, mode: &str, ok: bool) {
        let reply = self
            .request(
                json!({"type":"agent.rewind.request","agentId":id,"messageId":prompt,"mode":mode}),
                "agent.rewind.response",
            )
            .await;
        assert_eq!(reply["agentId"], id, "{reply}");
        assert_eq!(reply["ok"], ok, "{reply}");
        assert_eq!(reply["error"].is_string(), !ok, "{reply}");
    }
}

fn assert_capabilities(page: &Value) {
    let flags = &page["agent"]["capabilities"];
    let expected = CLAUDE_REWIND_CAPABILITIES;
    assert_eq!(
        flags["supportsRewindConversation"],
        expected.supports_rewind_conversation
    );
    assert_eq!(flags["supportsRewindFiles"], expected.supports_rewind_files);
    assert_eq!(flags["supportsRewindBoth"], expected.supports_rewind_both);
}

fn assert_resume(home: &Path, session_id: &str) {
    let args: Vec<String> =
        serde_json::from_slice(&fs::read(home.join("argv.json")).unwrap()).unwrap();
    assert!(
        args.iter().any(|s| s == &format!("--resume={session_id}"))
            || args.windows(2).any(|pair| pair == ["--resume", session_id]),
        "{args:?}"
    );
}

#[tokio::test]
async fn rewind_requires_workspace_write() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut reader = Client::connect(&daemon, Some(json!(["workspace.read"]))).await;
    let reply = reader.request(
        json!({"type":"agent.rewind.request","agentId":"missing","messageId":"first","mode":"conversation"}),
        "rpc_error",
    ).await;
    assert_eq!(reply["code"], "access_denied");
    let mut writer = Client::connect(&daemon, Some(json!(["workspace.write"]))).await;
    writer
        .rewind("missing", "first", "conversation", false)
        .await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn rewind_retires_suffix_and_resumes_shortened_transcript_after_restart() {
    exercise_rewind(true).await;
}

#[tokio::test]
async fn rewind_rebinds_live_session_and_retains_earlier_prompt_identity() {
    exercise_rewind(false).await;
}

#[tokio::test]
async fn rejected_and_unknown_provider_outcomes_leave_no_open_intent() {
    for behavior in ["reject", "malformed"] {
        let home = tempfile::tempdir().unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (daemon, mut client, id) = create(home.path(), dir.path(), behavior).await;
        client.subscribe(&id).await;
        client.turn(&id, "first").await;
        let before = client.history(&id, "projected").await;
        client.rewind(&id, "first", "both", false).await;
        let unchanged = client.history(&id, "projected").await;
        assert_eq!(unchanged["entries"], before["entries"]);
        assert_eq!(unchanged["retirements"], json!([]));
        client.rewind(&id, "first", "conversation", true).await;
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn rewind_reconciles_pre_upgrade_prompts_and_persists_surviving_ids() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, mut client, id) = create(home.path(), dir.path(), "").await;
    client.subscribe(&id).await;
    client.turn(&id, "first").await;
    client.turn(&id, "second").await;
    drop(client);
    daemon.shutdown().await.unwrap();
    let scope = TimelineScope::root(&id);
    let original = {
        let db = open_paseo_database(home.path(), &[TIMELINE_SCHEMA]).unwrap();
        let timeline = create_sqlite_timeline_backend(&db);
        let original = timeline.prompt_rows(&scope).unwrap()[0]
            .row
            .provider_message_id
            .clone()
            .unwrap();
        db.write(|sql| {
            let changed = sql.execute(
                "UPDATE timeline_rows SET row = json_remove(row, '$.providerMessageId')
                 WHERE item_type = 'user_message'",
                [],
            )?;
            assert_eq!(changed, 2);
            Ok(())
        })
        .unwrap();
        original
    };
    let daemon = start(home.path()).await;
    let mut client = Client::modern(&daemon).await;
    client.subscribe(&id).await;
    client.rewind(&id, "second", "conversation", true).await;
    {
        let db = open_paseo_database(home.path(), &[TIMELINE_SCHEMA]).unwrap();
        let rows = create_sqlite_timeline_backend(&db)
            .prompt_rows(&scope)
            .unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].row.provider_message_id.as_ref(), Some(&original));
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn rewind_rejects_mismatched_legacy_prompt_text() {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, mut client, id) = create(home.path(), dir.path(), "").await;
    client.subscribe(&id).await;
    client.turn(&id, "first").await;
    {
        let db = open_paseo_database(home.path(), &[TIMELINE_SCHEMA]).unwrap();
        db.write(|sql| {
            sql.execute(
                "UPDATE timeline_rows SET row = json_set(json_remove(row, '$.providerMessageId'),
                 '$.item.text', 'different') WHERE item_type = 'user_message'",
                [],
            )?;
            Ok(())
        })
        .unwrap();
    }
    let reply = client.request(
        json!({"type":"agent.rewind.request","agentId":id,"messageId":"first","mode":"conversation"}),
        "agent.rewind.response",
    ).await;
    assert_eq!(reply["ok"], false);
    assert!(
        reply["error"]
            .as_str()
            .unwrap()
            .contains("Claude transcript")
    );
    assert_eq!(
        client.history(&id, "projected").await["retirements"],
        json!([])
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn rewind_later_prompt_uses_batch_boundary() {
    for mode in ["conversation", "both"] {
        exercise_batch_rewind(mode).await;
    }
}

async fn exercise_batch_rewind(mode: &str) {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, mut client, id) = create(home.path(), dir.path(), "").await;
    client.subscribe(&id).await;
    client.turn(&id, "previous").await;
    client.turn(&id, "first").await;
    client.turn(&id, "second").await;
    {
        let db = open_paseo_database(home.path(), &[TIMELINE_SCHEMA]).unwrap();
        let timeline = create_sqlite_timeline_backend(&db);
        let scope = TimelineScope::root(&id);
        let rows = timeline.prompt_rows(&scope).unwrap();
        timeline
            .attach_provider_message_id(
                &scope,
                "second",
                rows[1].row.provider_message_id.as_deref().unwrap(),
                None,
            )
            .unwrap()
            .unwrap();
    }
    let before = client.history(&id, "projected").await;
    client.rewind(&id, "second", "files", true).await;
    let after = client.history(&id, "projected").await;
    assert_eq!(before["entries"], after["entries"]);
    assert_eq!(after["retirements"], json!([]));

    let rows = before["entries"].as_array().unwrap();
    let first = rows
        .iter()
        .position(|row| row["item"]["messageId"] == "first")
        .unwrap();
    client.rewind(&id, "second", mode, true).await;
    let after = client.history(&id, "projected").await;
    assert_eq!(after["entries"], json!(&rows[..first]));
    assert_eq!(
        after["retirements"][0]["retireFromSeq"],
        rows[first]["seqStart"]
    );
    daemon.shutdown().await.unwrap();
}

async fn exercise_rewind(restart: bool) {
    let home = tempfile::tempdir().unwrap();
    let dir = tempfile::tempdir().unwrap();
    let (daemon, mut client, agent_id) = create(home.path(), dir.path(), "").await;
    let id = agent_id.as_str();
    let subscription = client.subscribe(id).await;
    for prompt in ["first", "second", "third"] {
        client.turn(id, prompt).await;
    }
    let before = client.history(id, "projected").await;
    assert_capabilities(&before);
    let epoch = before["epoch"].as_str().unwrap();
    let rows = before["entries"].as_array().unwrap();
    let second = rows
        .iter()
        .position(|row| row["item"]["messageId"] == "second")
        .unwrap();
    let cut = &rows[second]["seqStart"];
    let seq = &before["window"]["nextSeq"];

    client.rewind(id, "unknown", "conversation", false).await;
    client.rewind(id, "second", "files", true).await;
    let unchanged = client.history(id, "projected").await;
    assert_eq!(unchanged["entries"], before["entries"]);
    assert_eq!(unchanged["retirements"], json!([]));
    assert_eq!(
        unchanged["agent"]["persistence"],
        before["agent"]["persistence"]
    );

    let mut legacy = Client::connect(&daemon, None).await;
    let legacy_subscription = legacy.subscribe(id).await;
    client.rewind(id, "second", "conversation", true).await;
    let delta = client.event("agent.timeline.rewind").await;
    assert_eq!(
        delta,
        json!({"agentId":id,"subscriptionId":subscription,"epoch":epoch,
                             "seq":seq,"retireFromSeq":cut})
    );
    let replacement = legacy.event("agent.timeline.replacement").await;
    let derived_epoch = format!("{epoch}.r1");
    assert_eq!(
        replacement,
        json!({"agentId":id,"subscriptionId":legacy_subscription,"epoch":derived_epoch})
    );
    let old_page = legacy.history(id, "projected").await;
    assert_eq!(old_page["epoch"], derived_epoch);
    assert!(old_page.get("retirements").is_none());
    let session = old_page["agent"]["persistence"]["sessionId"]
        .as_str()
        .unwrap();
    assert_ne!(session, before["agent"]["persistence"]["sessionId"]);
    let retirement = json!([{"seq":seq,"retireFromSeq":cut}]);
    {
        let page = client.history(id, "projected").await;
        assert_eq!(page["projection"], "projected");
        assert_eq!(page["epoch"], epoch);
        assert_eq!(page["entries"], json!(&rows[..second]));
        assert_eq!(page["retirements"], retirement);
    }
    client.rewind(id, "third", "conversation", false).await;
    drop((client, legacy));
    let daemon = if restart {
        daemon.shutdown().await.unwrap();
        start(home.path()).await
    } else {
        daemon
    };
    let mut client = Client::modern(&daemon).await;
    client.subscribe(id).await;
    let reopened = client.history(id, "projected").await;
    assert_capabilities(&reopened);
    assert_eq!(reopened["entries"], json!(&rows[..second]));
    assert_eq!(reopened["retirements"], retirement);
    assert_eq!(reopened["agent"]["persistence"]["sessionId"], session);
    let mut legacy = Client::connect(&daemon, None).await;
    legacy.subscribe(id).await;
    client.turn(id, "fourth").await;
    assert_resume(home.path(), session);
    loop {
        let stream = legacy.event("agent_stream").await;
        if stream["seq"].is_number() {
            assert_eq!(stream["epoch"], derived_epoch);
            break;
        }
    }
    let resumed = client.history(id, "projected").await;
    assert_eq!(
        resumed["entries"].as_array().unwrap().last().unwrap()["item"]["text"],
        "prior turns: 1"
    );

    // The first prompt's public ID must still work after Claude regenerated UUIDs.
    client.rewind(id, "first", "conversation", true).await;
    let empty = client.history(id, "projected").await;
    assert_eq!(empty["entries"], json!([]));
    // With no surviving rows between cuts, SQLite coalesces the two retirements.
    assert_eq!(
        empty["retirements"],
        json!([{"seq":resumed["window"]["nextSeq"],"retireFromSeq":rows[0]["seqStart"]}])
    );
    drop((client, legacy));
    let daemon = if restart {
        daemon.shutdown().await.unwrap();
        start(home.path()).await
    } else {
        daemon
    };
    let mut client = Client::modern(&daemon).await;
    client.subscribe(id).await;
    client.turn(id, "fresh").await;
    let fresh = client.history(id, "projected").await;
    assert_eq!(
        fresh["agent"]["persistence"]["sessionId"],
        empty["agent"]["persistence"]["sessionId"]
    );
    assert_eq!(
        fresh["entries"].as_array().unwrap().last().unwrap()["item"]["text"],
        "prior turns: 0"
    );
    client.rewind(id, "fresh", "both", true).await;
    assert_eq!(client.history(id, "projected").await["entries"], json!([]));
    daemon.shutdown().await.unwrap();
}

async fn create(home: &Path, dir: &Path, behavior: &str) -> (DaemonHandle, Client, String) {
    let fake = fake_claude::find().expect("required integration test fixture");
    fs::write(
        home.join("config.json"),
        json!({"agents":{"providers":{"claude":{"command":[fake]}}}}).to_string(),
    )
    .unwrap();
    let daemon = start(home).await;
    let mut client = Client::modern(&daemon).await;
    let created = client.request(json!({
        "type":"agent.create.request","config":{"provider":"claude","cwd":dir},
        "env":{"PASEO_FAKE_CLAUDE_REWIND_FILES":behavior,"PASEO_FAKE_CLAUDE_SCRIPT":"rewind","CLAUDE_CONFIG_DIR":home.join("claude"),
               "PASEO_FAKE_CLAUDE_RECORD_DIR":home}
    }), "agent.create.response").await;
    let id = created["agent"]["id"]
        .as_str()
        .unwrap_or_else(|| panic!("{created}"));
    (daemon, client, id.to_owned())
}
