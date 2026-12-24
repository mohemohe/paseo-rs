use crate::offline_daemon;
use std::{fs, time::Duration};

use crate::workspace_rpc::Client;
use futures_util::{SinkExt, StreamExt};
use paseo_core::config::set_persisted_config_value;
use paseo_daemon::{DaemonConfig, DaemonLaunchOptions, start_daemon_with_integrations_and_options};
use serde_json::{Value, json};
use tokio::time::timeout;
use tokio_tungstenite::{connect_async, tungstenite::Message};

// These tests assert the exact on-disk config, including its absence.
async fn start(home: &std::path::Path) -> paseo_daemon::DaemonHandle {
    paseo_daemon::start_daemon_with_integrations(
        DaemonConfig {
            paseo_home: home.into(),
            listen: "0".into(),
        },
        offline_daemon::integrations(),
    )
    .await
    .unwrap()
}

// Client::request checks the raw session message type and returns its JSON payload.
async fn get(client: &mut Client) -> Value {
    let payload = client
        .request(
            json!({"type":"get_daemon_config_request","requestId":"get"}),
            "get_daemon_config_response",
        )
        .await;
    assert_eq!(
        payload,
        json!({"requestId":"get","config":payload["config"]})
    );
    payload["config"].clone()
}

async fn set(client: &mut Client, patch: Value) -> Value {
    let payload = client
        .request(
            json!({"type":"set_daemon_config_request","requestId":"set","config":patch}),
            "set_daemon_config_response",
        )
        .await;
    assert_eq!(
        payload,
        json!({"requestId":"set","config":payload["config"]})
    );
    payload["config"].clone()
}

async fn reload(client: &mut Client, applied: &[&str], restart: &[&str], overrides: &[&str]) {
    let payload = client
        .request(
            json!({"type":"daemon.config.reload.request","requestId":"reload"}),
            "daemon.config.reload.response",
        )
        .await;
    assert_eq!(
        payload,
        json!({
            "requestId":"reload","appliedPaths":applied,
            "restartRequiredPaths":restart,"overrideControlledPaths":overrides
        })
    );
}

async fn subscribe(client: &mut Client) -> Value {
    let payload = client
        .request(
            json!({
                "type":"session.events.set_subscription.request",
                "events":["status.daemon_config_changed"]
            }),
            "session.events.set_subscription.response",
        )
        .await;
    assert!(payload["subscriptionId"].is_string());
    payload["subscriptionId"].clone()
}

#[tokio::test]
async fn empty_home_returns_upstream_defaults_without_writing() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut reader = Client::connect(&daemon, Some(json!(["daemon.read"]))).await;
    let config = get(&mut reader).await;
    assert_eq!(config["mcp"]["injectIntoAgents"], true);
    assert_eq!(config["browserTools"]["enabled"], false);
    assert_eq!(config["providers"], json!({}));
    assert_eq!(config["metadataGeneration"], json!({"providers":[]}));
    assert_eq!(config["autoArchiveAfterMerge"], false);
    assert_eq!(config["enableTerminalAgentHooks"], false);
    assert_eq!(config["appendSystemPrompt"], "");
    for request in [
        json!({"type":"set_daemon_config_request","config":{"autoArchiveAfterMerge":true}}),
        json!({"type":"daemon.config.reload.request"}),
    ] {
        assert_eq!(
            reader.request(request, "rpc_error").await["code"],
            "access_denied"
        );
    }
    assert!(!home.path().join("config.json").exists());
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn idle_runtime_cleanup_defaults_on_and_reloads_without_restart() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    assert_eq!(get(&mut client).await["idleRuntimeCleanup"], true);
    let config = set(&mut client, json!({"idleRuntimeCleanup":false})).await;
    assert_eq!(config["idleRuntimeCleanup"], false);
    reload(&mut client, &[], &[], &[]).await;
    let path = "agents.idleRuntimeCleanup";
    set_persisted_config_value(home.path(), path, json!(true)).unwrap();
    set_persisted_config_value(home.path(), "agents.resumeOnStartup", json!(true)).unwrap();
    set_persisted_config_value(home.path(), "agents.resumePrompt", json!("Continue now")).unwrap();
    reload(
        &mut client,
        &[path, "agents.resumeOnStartup", "agents.resumePrompt"],
        &[],
        &[],
    )
    .await;
    let view = get(&mut client).await;
    assert_eq!(view["resumeOnStartup"], true);
    assert_eq!(view["resumePrompt"], "Continue now");
    assert_eq!(get(&mut client).await["idleRuntimeCleanup"], true);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn terminal_agent_hooks_persist_explicit_values_across_reload() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    for enabled in [true, false] {
        let config = set(&mut client, json!({"enableTerminalAgentHooks":enabled})).await;
        assert_eq!(config["enableTerminalAgentHooks"], enabled);
        let saved: Value =
            serde_json::from_slice(&fs::read(home.path().join("config.json")).unwrap()).unwrap();
        assert_eq!(saved["daemon"]["enableTerminalAgentHooks"], enabled);
        reload(&mut client, &[], &[], &[]).await;
        assert_eq!(get(&mut client).await["enableTerminalAgentHooks"], enabled);
    }
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn first_save_on_empty_home_applies_usage_without_restart() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    assert!(!home.path().join("config.json").exists());
    let usage = "daemon.usage.enabled";
    set_persisted_config_value(home.path(), usage, json!(false)).unwrap();
    // The seeded main matches the managed default at startup.
    reload(&mut client, &[usage], &[], &[]).await;
    reload(&mut client, &[], &[], &[]).await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn reload_compares_main_to_startup_config_even_when_launch_listen_matches_edit() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.json");
    fs::write(&path, "{}").unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    fs::write(&path, r#"{"daemon":{"listen":"0"}}"#).unwrap();
    reload(&mut client, &[], &["daemon.listen"], &[]).await;
    reload(&mut client, &[], &["daemon.listen"], &[]).await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn patch_merges_latest_file_and_notifies_only_interested_owned_sessions() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut writer = Client::connect(&daemon, None).await;
    let mut reader = Client::connect(&daemon, Some(json!(["daemon.read"]))).await;
    let sub = subscribe(&mut reader).await;
    // A different writer edited the document after startup. The typed model
    // drops the extra registry key, so check the actual saved JSON as well.
    let path = home.path().join("config.json");
    let original = json!({
        "pluginRegistries":{"registry.test":{"authorization":"example","extra":42}},
        "agents":{"providers":{"claude":{"enabled":false}}},
        "daemon":{"autoArchiveAfterMerge":true,"agentProfiles":[
            {"id":"test","name":"Test","provider":"codex","options":{"plan_mode":true}}
        ]}
    });
    fs::write(&path, original.to_string()).unwrap();
    let mut expected = get(&mut reader).await;
    assert_eq!(expected["autoArchiveAfterMerge"], true);
    assert_eq!(
        expected["agentProfiles"][0]["featureValues"],
        json!({"plan_mode":true})
    );
    assert!(expected.get("pluginRegistries").is_none());
    expected["appendSystemPrompt"] = json!("Use the test workspace.");
    expected["providers"]["claude"]["env"] = json!({"PROJECT":"demo"});
    let config = set(
        &mut writer,
        json!({
            "appendSystemPrompt":"Use the test workspace.",
            "providers":{"claude":{"env":{"PROJECT":"demo"}}}
        }),
    )
    .await;
    assert_eq!(config, expected);
    assert_eq!(
        reader.event("status").await,
        json!({
            "status":"daemon_config_changed","config":config,"subscriptionId":sub
        })
    );
    let saved: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    assert_eq!(saved["pluginRegistries"], original["pluginRegistries"]);
    assert_eq!(
        saved["daemon"]["appendSystemPrompt"],
        "Use the test workspace."
    );
    assert_eq!(saved["daemon"]["autoArchiveAfterMerge"], true);
    assert_eq!(
        saved["agents"]["providers"]["claude"],
        json!({
            "enabled":false,"env":{"PROJECT":"demo"}
        })
    );
    assert_eq!(get(&mut writer).await, config);
    assert!(
        !writer
            .events
            .iter()
            .any(|event| event["payload"]["status"] == "daemon_config_changed")
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn concurrent_tool_patches_preserve_each_other_and_sync_legacy_keys() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut first = Client::connect(&daemon, None).await;
    let mut second = Client::connect(&daemon, None).await;
    tokio::join!(
        set(&mut first, json!({"mcp":{"injectIntoAgents":false}})),
        set(&mut second, json!({"tools":{"groups":{"browser":true}}})),
    );
    let config = get(&mut first).await;
    assert_eq!(config["mcp"]["injectIntoAgents"], false);
    assert_eq!(config["tools"]["enabled"], false);
    assert_eq!(config["browserTools"]["enabled"], true);
    assert_eq!(config["tools"]["groups"]["browser"], true);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn provider_removal_and_legacy_profile_edits_round_trip() {
    let home = tempfile::tempdir().unwrap();
    fs::write(home.path().join("config.json"), "{}").unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let config = set(&mut client, json!({
        "providers":{"claude":{"shownModels":["a","b","a"],"env":{"FIRST":"one"}}},
        "metadataGeneration":{"providers":[{"provider":"claude"}],"instructions":"  summarize  "},
        "agentProfiles":[{"id":"p","name":"Profile","provider":"codex","options":{"keep":1},"systemPrompt":"  remember  "}]
    })).await;
    assert_eq!(
        config["providers"]["claude"]["shownModels"],
        json!(["a", "b"])
    );
    assert_eq!(config["metadataGeneration"]["instructions"], "summarize");
    let config = set(&mut client, json!({
        "providers":{"claude":{"shownModels":[],"env":{"SECOND":"two"}}},
        "agentProfiles":[{"id":"p","name":"Edited","provider":"codex","featureValues":{"fast_mode":true}}]
    })).await;
    assert_eq!(
        config["providers"]["claude"],
        json!({"env":{"SECOND":"two"}}),
        "a key that the new environment leaves out is gone"
    );
    let profile = &config["agentProfiles"][0];
    assert_eq!(profile["systemPrompt"], "remember");
    assert_eq!(
        profile["featureValues"],
        json!({"keep":1,"service_tier":"fast"})
    );
    assert_eq!(profile["featureValues"], profile["options"]);
    let config = set(
        &mut client,
        json!({"removeProviders":["claude"],"metadataGeneration":{"instructions":" "}}),
    )
    .await;
    assert_eq!(config["providers"], json!({}));
    assert_eq!(config["metadataGeneration"], json!({"providers":[]}));
    assert_eq!(get(&mut client).await, config);
    reload(
        &mut client,
        &[],
        &["agents.metadataGeneration", "daemon.agentProfiles"],
        &[],
    )
    .await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn speech_key_replacement_is_persisted_without_exposing_or_broadcasting_it() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    subscribe(&mut client).await;
    let patch =
        |key: &str| json!({"features":{"dictation":{"stt":{"provider":"openai","apiKey":key}}}});
    let config = set(&mut client, patch("test-key-one")).await;
    assert_eq!(
        config["features"]["dictation"]["stt"],
        json!({"provider":"openai","hasApiKey":true})
    );
    assert_eq!(client.event("status").await["config"], config);
    assert_eq!(set(&mut client, patch("test-key-two")).await, config);
    assert_eq!(get(&mut client).await, config);
    assert!(
        !client
            .events
            .iter()
            .any(|e| e["payload"]["status"] == "daemon_config_changed")
    );
    let persisted: Value =
        serde_json::from_slice(&fs::read(home.path().join("config.json")).unwrap()).unwrap();
    assert_eq!(
        persisted["features"]["dictation"]["stt"]["apiKey"],
        "test-key-two"
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn unrelated_set_preserves_pending_reload_and_compacts_changed_paths() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.json");
    fs::write(&path, "{}").unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    fs::write(&path, json!({
        "agents":{"skills":{"selection":{"mode":"custom","skills":["test"]}},
                  "metadataGeneration":{"instructions":"summarize","providers":[{"provider":"claude"}]}},
        "worktrees":{"root":"custom"},
        "daemon":{"enableTerminalAgentHooks":true},
        "pluginsEnabled":true
    }).to_string()).unwrap();
    set(&mut client, json!({"appendSystemPrompt":"new"})).await;
    let pending = &["agents.metadataGeneration"];
    reload(
        &mut client,
        &[
            "agents.skills.selection",
            "daemon.enableTerminalAgentHooks",
            "worktrees.root",
        ],
        pending,
        &[],
    )
    .await;
    reload(&mut client, &[], pending, &[]).await;
    fs::write(&path, "{}").unwrap();
    reload(
        &mut client,
        &[
            "agents.skills.selection",
            "daemon.appendSystemPrompt",
            "daemon.enableTerminalAgentHooks",
            "pluginsEnabled",
            "worktrees.root",
        ],
        &[],
        &[],
    )
    .await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn ignored_unchanged_and_invalid_patches_preserve_bytes_and_emit_nothing() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.json");
    let original = r#"{ "daemon": { "autoArchiveAfterMerge": false } }"#;
    fs::write(&path, original).unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    subscribe(&mut client).await;
    let config = get(&mut client).await;
    for patch in [
        json!({"listen":"9999","mcp":{"enabled":false},"unknown":true}),
        json!({"autoArchiveAfterMerge":false}),
    ] {
        assert_eq!(set(&mut client, patch).await, config);
    }
    let error = client
        .request(
            json!({
                "type":"set_daemon_config_request",
                "config":{"autoArchiveAfterMerge":true,"providers":{"claude":{"command":[]}}}
            }),
            "rpc_error",
        )
        .await;
    assert_eq!(error["requestType"], "set_daemon_config_request");
    assert_eq!(error["code"], "handler_error");
    assert!(
        error["error"]
            .as_str()
            .unwrap()
            .starts_with("Request failed: ")
    );
    assert_eq!(fs::read_to_string(path).unwrap(), original);
    assert_eq!(get(&mut client).await, config);
    assert!(
        !client
            .events
            .iter()
            .any(|event| event["payload"]["status"] == "daemon_config_changed")
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn reload_reconciles_extra_listeners_without_interrupting_retained_connections() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.json");
    let save =
        |listen: &str| fs::write(&path, json!({"daemon":{"listen":listen}}).to_string()).unwrap();
    save("0");
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let extra = crate::ports::reserved_addr();
    save(&format!("0,{extra}"));
    reload(&mut client, &["daemon.listen"], &[], &[]).await;
    let (mut socket, _) = connect_async(format!("ws://{extra}/ws")).await.unwrap();
    reload(&mut client, &[], &[], &[]).await;

    let other = crate::ports::reserved_addr();
    save(&format!("0,{extra},{other},{extra}"));
    reload(&mut client, &["daemon.listen"], &[], &[]).await;
    assert_eq!(daemon.extra_local_addrs(), vec![extra, other]);
    save(&format!("0,{other},{extra}"));
    reload(&mut client, &["daemon.listen"], &[], &[]).await;
    // Retained bindings stay in their original order on subsequent reloads.
    reload(&mut client, &["daemon.listen"], &[], &[]).await;
    socket
        .send(Message::text(
            r#"{"type":"hello","clientId":"retained","clientType":"cli","protocolVersion":1}"#,
        ))
        .await
        .unwrap();
    let frame = timeout(Duration::from_secs(5), socket.next())
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(frame.to_text().unwrap().contains("server_info"));

    save("0");
    reload(&mut client, &["daemon.listen"], &[], &[]).await;
    assert!(daemon.extra_local_addrs().is_empty());
    // Reload joins the accept tasks before replying. Probe the TCP endpoint
    // separately, since another process can briefly reuse the released port.
    timeout(Duration::from_secs(10), async {
        loop {
            match tokio::net::TcpStream::connect(extra).await {
                Err(error) if error.kind() == std::io::ErrorKind::ConnectionRefused => break,
                Err(error) => panic!("unexpected error connecting to {extra}: {error}"),
                Ok(stream) => {
                    drop(stream);
                    tokio::task::yield_now().await;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("removed listener {extra} did not refuse connections"));
    timeout(Duration::from_secs(5), async {
        while let Some(Ok(frame)) = socket.next().await {
            if frame.is_close() {
                break;
            }
        }
    })
    .await
    .unwrap();
    reload(&mut client, &[], &[], &[]).await;
    save(&crate::ports::reserved_addr().to_string());
    reload(&mut client, &[], &["daemon.listen"], &[]).await;
    let _fresh = Client::connect(&daemon, None).await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn reload_replies_before_closing_its_own_extra_listener() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.json");
    fs::write(&path, "{}").unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    reload(&mut client, &[], &[], &[]).await;
    let extra = crate::ports::reserved_addr();
    let listen = format!("127.0.0.1:6767,{extra}");
    fs::write(&path, json!({"daemon":{"listen":listen}}).to_string()).unwrap();
    reload(&mut client, &["daemon.listen"], &[], &[]).await;

    let (mut socket, _) = connect_async(format!("ws://{extra}/ws")).await.unwrap();
    socket
        .send(Message::text(
            r#"{"type":"hello","clientId":"remove-self","clientType":"cli","protocolVersion":1}"#,
        ))
        .await
        .unwrap();
    fs::write(&path, "{}").unwrap();
    socket.send(Message::text(
        r#"{"type":"session","message":{"type":"daemon.config.reload.request","requestId":"remove"}}"#,
    )).await.unwrap();
    timeout(Duration::from_secs(5), async {
        let mut replied = false;
        loop {
            let frame = socket.next().await.unwrap().unwrap();
            if frame.is_close() {
                assert!(replied, "closed before reload response");
                break;
            }
            let value: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
            let message = &value["message"];
            if message["payload"]["requestId"] == "remove" {
                assert_eq!(message["type"], "daemon.config.reload.response");
                assert_eq!(message["payload"]["appliedPaths"], json!(["daemon.listen"]));
                assert_eq!(message["payload"]["restartRequiredPaths"], json!([]));
                replied = true;
            }
        }
    })
    .await
    .unwrap();
    reload(&mut client, &[], &[], &[]).await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn listen_restart_is_sticky_but_override_is_only_reported_on_change() {
    for listen_override in [false, true] {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("config.json");
        let original = json!({"daemon":{"listen":"0"}});
        fs::write(&path, original.to_string()).unwrap();
        let daemon = start_daemon_with_integrations_and_options(
            DaemonConfig {
                paseo_home: home.path().to_owned(),
                listen: "0".into(),
            },
            DaemonLaunchOptions {
                listen_override,
                ..Default::default()
            },
            offline_daemon::integrations(),
        )
        .await
        .unwrap();
        let mut client = Client::connect(&daemon, None).await;
        fs::write(
            &path,
            r#"{"daemon":{"listen":"localhost:bad"},"pluginsEnabled":true}"#,
        )
        .unwrap();
        let error = client
            .request(json!({"type":"daemon.config.reload.request"}), "rpc_error")
            .await;
        assert_eq!(error["code"], "handler_error");
        assert!(error["error"].as_str().unwrap().contains("daemon.listen"));
        fs::write(&path, original.to_string()).unwrap();
        reload(&mut client, &[], &[], &[]).await;
        fs::write(
            &path,
            json!({"daemon":{"listen":"127.0.0.1:6789"}}).to_string(),
        )
        .unwrap();
        if listen_override {
            reload(&mut client, &[], &[], &["daemon.listen"]).await;
            reload(&mut client, &[], &[], &[]).await;
        } else {
            reload(&mut client, &[], &["daemon.listen"], &[]).await;
            reload(&mut client, &[], &["daemon.listen"], &[]).await;
            fs::write(&path, original.to_string()).unwrap();
            reload(&mut client, &[], &[], &[]).await;
        }
        for listen in ["0.0.0.0:6767", "/tmp/paseo.sock"] {
            fs::write(&path, json!({"daemon":{"listen":listen}}).to_string()).unwrap();
            if listen_override {
                reload(&mut client, &[], &[], &["daemon.listen"]).await;
            } else {
                reload(&mut client, &[], &["daemon.listen"], &[]).await;
            }
        }
        let extra = crate::ports::reserved_addr();
        let listen = format!("127.0.0.1:6767,{extra}");
        fs::write(&path, json!({"daemon":{"listen":listen}}).to_string()).unwrap();
        if listen_override {
            reload(&mut client, &[], &[], &["daemon.listen"]).await;
            assert!(daemon.extra_local_addrs().is_empty());
        } else {
            reload(&mut client, &["daemon.listen"], &["daemon.listen"], &[]).await;
            assert_eq!(daemon.extra_local_addrs(), vec![extra]);
            reload(&mut client, &[], &["daemon.listen"], &[]).await;
        }
        daemon.shutdown().await.unwrap();
    }
}

#[tokio::test]
async fn failed_reload_keeps_snapshot_then_live_reload_notifies_legacy_client() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.json");
    fs::write(&path, "{}").unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let (mut legacy, _) = connect_async(format!("ws://{}/ws", daemon.local_addr()))
        .await
        .unwrap();
    legacy
        .send(Message::text(
            json!({
                "type":"hello","clientId":"legacy","clientType":"cli","protocolVersion":1
            })
            .to_string(),
        ))
        .await
        .unwrap();
    let mut receive = async || loop {
        let frame = timeout(Duration::from_secs(10), legacy.next())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let frame: Value = serde_json::from_str(frame.to_text().unwrap()).unwrap();
        assert_eq!(frame["type"], "session");
        if frame["message"]["type"] != "activity_log" {
            break frame["message"].clone();
        }
    };
    assert_eq!(receive().await["payload"]["status"], "server_info");
    fs::write(&path, "{").unwrap();
    let error = client
        .request(json!({"type":"daemon.config.reload.request"}), "rpc_error")
        .await;
    assert_eq!(error["requestType"], "daemon.config.reload.request");
    assert_eq!(error["code"], "handler_error");
    assert!(error["error"].as_str().unwrap().contains("config.json"));
    fs::write(
        &path,
        json!({
            "daemon":{"usage":{"enabled":false}},
            "agents":{"providers":{"claude":{
                "env":{"PROJECT":"reloaded"},
                "paseoTools":{"enabled":false}
            }}}
        })
        .to_string(),
    )
    .unwrap();
    let config = get(&mut client).await;
    assert_eq!(config["providers"]["claude"]["env"]["PROJECT"], "reloaded");
    assert_eq!(
        config["providers"]["claude"]["paseoTools"]["enabled"],
        false
    );
    reload(
        &mut client,
        &["agents.providers", "daemon.usage.enabled"],
        &[],
        &[],
    )
    .await;
    assert_eq!(
        receive().await,
        json!({
            "type":"status","payload":{"status":"daemon_config_changed","config":config}
        })
    );
    let reports = client
        .request(
            json!({"type":"usage.list_reports.request"}),
            "usage.list_reports.response",
        )
        .await;
    assert_eq!(reports["error"], "Usage is off on this host.");
    reload(&mut client, &[], &[], &[]).await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugin_toggle_tracks_applied_state_across_set_and_reload() {
    let home = tempfile::tempdir().unwrap();
    fs::write(
        home.path().join("config.json"),
        r#"{"pluginsEnabled":false}"#,
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    set(&mut client, json!({"pluginsEnabled":true})).await;
    reload(&mut client, &[], &[], &[]).await;
    fs::write(
        home.path().join("config.json"),
        r#"{"pluginsEnabled":false}"#,
    )
    .unwrap();
    reload(&mut client, &["pluginsEnabled"], &[], &[]).await;
    reload(&mut client, &[], &[], &[]).await;
    set(&mut client, json!({"pluginsEnabled":false})).await;
    reload(&mut client, &[], &[], &[]).await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn plugin_replacement_removes_entries_added_since_startup() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let path = home.path().join("config.json");
    let plugins = json!({"new-plugin":{"source":"directory","path":home.path().join("plugin"),"enabled":false}});
    set_persisted_config_value(home.path(), "plugins", plugins.clone()).unwrap();
    assert_eq!(get(&mut client).await["plugins"], plugins);
    reload(
        &mut client,
        &[],
        &[
            "plugins.new-plugin.enabled",
            "plugins.new-plugin.path",
            "plugins.new-plugin.source",
        ],
        &[],
    )
    .await;
    assert_eq!(
        set(&mut client, json!({"plugins":{}})).await["plugins"],
        json!({})
    );
    let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(saved["plugins"], json!({}));
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn disabling_legacy_provider_keeps_command_env_and_unknown_fields() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.json");
    let argv = json!(["offline-wrapper", "--test"]);
    let env = json!({"PROJECT":"demo"});
    fs::write(
        &path,
        json!({"agents":{"providers":{"claude":{
            "command":{"mode":"replace","argv":argv},"env":env,"future":42
        }}}})
        .to_string(),
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    let config = set(
        &mut client,
        json!({"providers":{"claude":{"enabled":false}}}),
    )
    .await;
    assert_eq!(config["providers"]["claude"]["enabled"], false);
    let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    assert_eq!(
        saved["agents"]["providers"]["claude"],
        json!({"command":argv,"env":env,"enabled":false,"future":42})
    );
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn normalized_speech_provider_keeps_credentials_on_model_change() {
    let home = tempfile::tempdir().unwrap();
    let path = home.path().join("config.json");
    fs::write(
        &path,
        json!({"features":{"dictation":{"stt":{
            "provider":" OpenAI ","apiKey":"test-key","baseUrl":"https://example.com"
        }}}})
        .to_string(),
    )
    .unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    set(
        &mut client,
        json!({"features":{"dictation":{"stt":{"provider":"openai","model":"whisper-1"}}}}),
    )
    .await;
    let saved: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
    let stt = &saved["features"]["dictation"]["stt"];
    assert_eq!(stt["model"], "whisper-1");
    assert_eq!(stt["apiKey"], "test-key");
    assert_eq!(stt["baseUrl"], "https://example.com");
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn reload_reports_reordered_extras_and_keeps_their_bindings() {
    let home = tempfile::tempdir().unwrap();
    let first = crate::ports::reserved_addr();
    let second = crate::ports::reserved_addr();
    let save = |a, b| {
        fs::write(
            home.path().join("config.json"),
            json!({"daemon":{"listen":format!("0,{a},{b}")}}).to_string(),
        )
        .unwrap();
    };
    fs::write(
        home.path().join("config.json"),
        r#"{"daemon":{"listen":"0"}}"#,
    )
    .unwrap();
    let daemon = start(home.path()).await;
    save(first, second);
    let mut client = Client::connect(&daemon, None).await;
    reload(&mut client, &["daemon.listen"], &[], &[]).await;
    assert_eq!(daemon.extra_local_addrs(), vec![first, second]);
    save(second, first);
    reload(&mut client, &["daemon.listen"], &[], &[]).await;
    assert_eq!(daemon.extra_local_addrs(), vec![first, second]);
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn unrelated_set_preserves_pending_empty_provider_override() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    set_persisted_config_value(home.path(), "agents.providers", json!({"claude": {}})).unwrap();
    let config = set(&mut client, json!({"appendSystemPrompt":"new"})).await;
    assert_eq!(config["providers"]["claude"], json!({}));
    reload(&mut client, &["agents.providers"], &[], &[]).await;
    reload(&mut client, &[], &[], &[]).await;
    daemon.shutdown().await.unwrap();
}

#[tokio::test]
async fn reload_reports_empty_provider_override_addition_and_removal() {
    let home = tempfile::tempdir().unwrap();
    let daemon = start(home.path()).await;
    let mut client = Client::connect(&daemon, None).await;
    for providers in [json!({"claude": {}}), json!({})] {
        set_persisted_config_value(home.path(), "agents.providers", providers).unwrap();
        reload(&mut client, &["agents.providers"], &[], &[]).await;
        reload(&mut client, &[], &[], &[]).await;
    }
    daemon.shutdown().await.unwrap();
}
