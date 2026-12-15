//! Session configuration (model, permission mode, effort, fast mode,
//! ultracode) and multi-block prompts against the fake Claude CLI.

use paseo_agent::{
    ClaudeAgentSession, ClaudeApplyFlagSettingsRequest, ClaudeCliLauncher, ClaudeControlError,
    ClaudeControlRequest, ClaudeControlRequestInner, ClaudeEffortLevel, ClaudeError,
    ClaudeFlagSettings, ClaudeInboundFrame, ClaudeModelSettings, ClaudeOutboundFrame,
    ClaudePermissionMode, ClaudeSessionOptions, ClaudeSetModelRequest,
    ClaudeSetPermissionModeRequest, ClaudeWireCodec, build_claude_prompt,
};
use paseo_protocol::{AgentAttachment, AgentStreamEvent, ImageAttachment};
use serde_json::{Map, Value, json};
use std::path::PathBuf;
use std::time::Duration;
use tempfile::TempDir;

fn fake_claude_path() -> PathBuf {
    let path = std::env::var_os("CARGO_BIN_EXE_paseo-agent-fake-claude")
        .or_else(|| std::env::var_os("CARGO_BIN_EXE_paseo_agent_fake_claude"))
        .expect("the paseo-agent-fake-claude binary target should be built for integration tests");
    PathBuf::from(path)
}

fn fake_options(temp: &TempDir, script: &str) -> ClaudeSessionOptions {
    let mut options = ClaudeSessionOptions {
        cwd: temp.path().to_path_buf(),
        include_partial_messages: true,
        permission_mode: Some(ClaudePermissionMode::Default),
        ..ClaudeSessionOptions::default()
    };
    options
        .env
        .insert("PASEO_FAKE_CLAUDE_SCRIPT".to_string(), script.to_string());
    options.env.insert(
        "PASEO_FAKE_CLAUDE_RECORD_DIR".to_string(),
        temp.path().join("record").display().to_string(),
    );
    options
}

async fn start(options: &ClaudeSessionOptions) -> ClaudeAgentSession {
    let spec = ClaudeCliLauncher::new(fake_claude_path())
        .build_spec(options)
        .expect("launch spec");
    tokio::time::timeout(Duration::from_secs(5), ClaudeAgentSession::start(spec))
        .await
        .expect("session start timed out")
        .expect("session start")
}

fn recorded_jsonl(temp: &TempDir, name: &str) -> Vec<Value> {
    std::fs::read_to_string(temp.path().join("record").join(name))
        .unwrap_or_default()
        .lines()
        .map(|line| serde_json::from_str(line).expect("recorded JSON line"))
        .collect()
}

fn recorded_control_requests(temp: &TempDir, subtypes: &[&str]) -> Vec<Value> {
    recorded_jsonl(temp, "stdin.jsonl")
        .into_iter()
        .filter(|frame| frame["type"] == "control_request")
        .filter(|frame| {
            frame["request"]["subtype"]
                .as_str()
                .is_some_and(|subtype| subtypes.contains(&subtype))
        })
        .collect()
}

async fn wait_for_turn_completed(session: &mut ClaudeAgentSession) -> AgentStreamEvent {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), session.next_event())
            .await
            .expect("timed out waiting for an agent event")
            .expect("event stream closed");
        if matches!(event, AgentStreamEvent::TurnCompleted { .. }) {
            return event;
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn result_only_metrics_use_the_launch_model_then_acknowledged_model_changes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut options = fake_options(&temp, "result-only");
    options.model = Some("sonnet".into());
    let mut session = start(&options).await;
    for model in [Some("sonnet"), Some("opus"), None] {
        if model != Some("sonnet") {
            session.set_model(model).await.expect("set_model");
        }
        session.send_prompt("prompt").await.expect("prompt");
        let completed = wait_for_turn_completed(&mut session).await;
        let AgentStreamEvent::TurnCompleted {
            metrics: Some(rows),
            ..
        } = completed
        else {
            panic!("missing metrics");
        };
        let row = rows.iter().find(|row| row.label == "Model");
        assert_eq!(row.map(|row| row.value.as_str()), model);
    }
    session.close().await.expect("close");
}

#[test]
fn session_config_requests_encode_with_sdk_field_names() {
    let encode = |inner: ClaudeControlRequestInner| {
        let line = ClaudeWireCodec::encode_outbound(&ClaudeOutboundFrame::ControlRequest(
            ClaudeControlRequest {
                request_id: "req-1".to_string(),
                request: inner,
            },
        ))
        .expect("encode");
        assert!(line.ends_with('\n'));
        serde_json::from_str::<Value>(&line).expect("json")
    };
    assert_eq!(
        encode(ClaudeControlRequestInner::SetPermissionMode(
            ClaudeSetPermissionModeRequest {
                mode: "auto".to_string(),
                extra: Map::new(),
            }
        )),
        json!({"type":"control_request","request_id":"req-1","request":{"subtype":"set_permission_mode","mode":"auto"}})
    );
    assert_eq!(
        encode(ClaudeControlRequestInner::SetModel(ClaudeSetModelRequest {
            model: Some("claude-opus-5-5".to_string()),
            extra: Map::new(),
        })),
        json!({"type":"control_request","request_id":"req-1","request":{"subtype":"set_model","model":"claude-opus-5-5"}})
    );
    // `setModel(undefined)`: JSON.stringify drops the key.
    assert_eq!(
        encode(ClaudeControlRequestInner::SetModel(
            ClaudeSetModelRequest::default()
        )),
        json!({"type":"control_request","request_id":"req-1","request":{"subtype":"set_model"}})
    );
    let settings = ClaudeFlagSettings {
        effort_level: Some(ClaudeEffortLevel::High),
        fast_mode: None,
        ultracode: Some(true),
    };
    assert_eq!(
        encode(ClaudeControlRequestInner::ApplyFlagSettings(
            ClaudeApplyFlagSettingsRequest {
                settings: settings.to_json_map(),
                extra: Map::new(),
            }
        )),
        json!({"type":"control_request","request_id":"req-1","request":{"subtype":"apply_flag_settings","settings":{"effortLevel":"high","ultracode":true}}})
    );

    let decoded = ClaudeWireCodec::decode_line(
        r#"{"type":"control_request","request_id":"r","request":{"subtype":"apply_flag_settings","settings":{"fastMode":true}}}"#,
    )
    .expect("decode");
    let ClaudeInboundFrame::ControlRequest(request) = decoded else {
        panic!("expected a control request");
    };
    assert!(matches!(
        request.request,
        ClaudeControlRequestInner::ApplyFlagSettings(ClaudeApplyFlagSettingsRequest { ref settings, .. })
            if settings.get("fastMode") == Some(&Value::Bool(true))
    ));
    // A malformed host-only subtype from the CLI stays unknown, not fatal.
    let decoded = ClaudeWireCodec::decode_line(
        r#"{"type":"control_request","request_id":"r","request":{"subtype":"set_permission_mode"}}"#,
    )
    .expect("decode");
    assert!(matches!(
        decoded,
        ClaudeInboundFrame::ControlRequest(ClaudeControlRequest {
            request: ClaudeControlRequestInner::Unknown { .. },
            ..
        })
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn live_config_changes_reach_the_cli_as_sdk_control_requests() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut session = start(&fake_options(&temp, "stream")).await;

    session
        .set_permission_mode(ClaudePermissionMode::Auto)
        .await
        .expect("set_permission_mode");
    session
        .set_model(Some(" claude-opus-5-5 "))
        .await
        .expect("set_model");
    session
        .apply_flag_settings(&ClaudeFlagSettings {
            effort_level: Some(ClaudeEffortLevel::XHigh),
            fast_mode: None,
            ultracode: Some(true),
        })
        .await
        .expect("apply effort");
    session
        .apply_flag_settings(&ClaudeFlagSettings {
            fast_mode: Some(true),
            ..ClaudeFlagSettings::default()
        })
        .await
        .expect("apply fast mode");
    session.set_model(Some("  ")).await.expect("default model");

    let requests = recorded_control_requests(
        &temp,
        &["set_permission_mode", "set_model", "apply_flag_settings"],
    )
    .into_iter()
    .map(|frame| frame["request"].clone())
    .collect::<Vec<_>>();
    assert_eq!(
        requests,
        vec![
            json!({"subtype":"set_permission_mode","mode":"auto"}),
            json!({"subtype":"set_model","model":"claude-opus-5-5"}),
            json!({"subtype":"apply_flag_settings","settings":{"effortLevel":"xhigh","ultracode":true}}),
            json!({"subtype":"apply_flag_settings","settings":{"fastMode":true}}),
            json!({"subtype":"set_model"}),
        ]
    );
    let controls = recorded_jsonl(&temp, "controls.jsonl");
    assert!(controls.iter().all(|entry| entry["accepted"] == true));
    assert_eq!(
        controls.last().map(|entry| entry["state"].clone()),
        Some(json!({
            "model": "claude-sonnet-4-5",
            "permissionMode": "auto",
            "flagSettings": {"effortLevel":"xhigh","fastMode":true,"ultracode":true}
        }))
    );

    // The session keeps working after reconfiguration.
    session.send_prompt("after config").await.expect("prompt");
    wait_for_turn_completed(&mut session).await;
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_config_request_is_a_remote_error_and_session_stays_usable() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut session = start(&fake_options(&temp, "controls-unsupported")).await;
    let error = session
        .set_model(Some("claude-opus-5-5"))
        .await
        .expect_err("unsupported set_model");
    match error {
        ClaudeError::Control(ClaudeControlError::Remote {
            error, error_code, ..
        }) => {
            assert!(error.contains("set_model"), "{error}");
            assert_eq!(error_code.as_deref(), Some("unsupported_subtype"));
        }
        other => panic!("expected a remote control error, got {other:?}"),
    }
    let error = session
        .apply_flag_settings(&ClaudeFlagSettings {
            fast_mode: Some(true),
            ..ClaudeFlagSettings::default()
        })
        .await
        .expect_err("unsupported apply_flag_settings");
    assert!(matches!(
        error,
        ClaudeError::Control(ClaudeControlError::Remote { .. })
    ));
    session.send_prompt("still alive").await.expect("prompt");
    wait_for_turn_completed(&mut session).await;
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn unanswered_config_request_times_out_and_is_cancelled_on_the_wire() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut session = start(&fake_options(&temp, "controls-silent")).await;
    session.set_control_request_timeout(Duration::from_millis(150));
    let error = session
        .set_permission_mode(ClaudePermissionMode::Plan)
        .await
        .expect_err("timeout");
    let ClaudeError::Control(ClaudeControlError::Timeout {
        request_id,
        subtype,
        timeout_ms,
    }) = error
    else {
        panic!("expected a control timeout, got {error:?}");
    };
    assert_eq!(subtype, "set_permission_mode");
    assert_eq!(timeout_ms, 150);
    let cancel_path = temp.path().join("record/stdin.jsonl");
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let recorded = std::fs::read_to_string(&cancel_path).unwrap_or_default();
            if recorded.lines().any(|line| {
                serde_json::from_str::<Value>(line).is_ok_and(|frame| {
                    frame == json!({"type":"control_cancel_request","request_id":request_id})
                })
            }) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("control_cancel_request was not written");

    // Empty settings are refused locally without touching the wire.
    let error = session
        .apply_flag_settings(&ClaudeFlagSettings::default())
        .await
        .expect_err("empty settings");
    assert!(matches!(error, ClaudeError::InvalidState { .. }));
    assert!(recorded_control_requests(&temp, &["apply_flag_settings"]).is_empty());
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn launch_options_follow_upstream_mapping_into_sdk_argv() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut options = fake_options(&temp, "stream");
    let model = ClaudeModelSettings {
        model: Some("claude-opus-5-5".to_string()),
        thinking_option_id: Some("high".to_string()),
        fast_mode: Some(true),
        ultracode: Some(true),
        independent_ultracode: true,
    };
    model.apply_to_launch(&mut options).expect("launch options");
    let mut session = start(&options).await;
    // Upstream re-applies fast/ultracode right after starting the query.
    let post_launch = model
        .post_launch_flag_settings()
        .expect("post-launch flags");
    session
        .apply_flag_settings(&post_launch)
        .await
        .expect("post-launch apply");

    let argv: Vec<String> = serde_json::from_str(
        &std::fs::read_to_string(temp.path().join("record/argv.json")).expect("argv"),
    )
    .expect("argv json");
    let index = |needle: &str| {
        argv.iter()
            .position(|arg| arg == needle)
            .unwrap_or_else(|| panic!("missing {needle}: {argv:?}"))
    };
    assert!(index("--thinking=adaptive") < index("--thinking-display=summarized"));
    assert!(index("--thinking-display=summarized") < index("--effort=high"));
    assert!(index("--effort=high") < index("--model=claude-opus-5-5"));
    assert!(index("--model=claude-opus-5-5") < index("--permission-prompt-tool=stdio"));
    let settings = index("--settings");
    assert_eq!(
        settings,
        argv.len() - 2,
        "settings are the trailing extra arg"
    );
    assert_eq!(
        serde_json::from_str::<Value>(&argv[settings + 1]).expect("settings json"),
        json!({"fastMode":true,"ultracode":true})
    );
    assert!(
        !argv
            .iter()
            .any(|arg| arg.contains("dangerously-skip-permissions"))
    );
    let controls = recorded_jsonl(&temp, "controls.jsonl");
    assert_eq!(
        controls.last().map(|entry| entry["state"].clone()),
        Some(json!({
            "model": "claude-opus-5-5",
            "permissionMode": "default",
            "flagSettings": {"fastMode":true,"ultracode":true}
        }))
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn prompts_carry_base64_images_and_rendered_attachments() {
    let temp = tempfile::tempdir().expect("tempdir");
    let mut session = start(&fake_options(&temp, "stream")).await;
    let attachments: Vec<AgentAttachment> = serde_json::from_value(json!([
        {"type":"uploaded_file","id":"u1","fileName":"notes.md","mimeType":"text/markdown","size":42,"path":"/home/u/.paseo/uploads/u1/notes.md"},
        {"type":"text","mimeType":"text/plain","text":"pasted snippet"}
    ]))
    .expect("attachments");
    let prompt = build_claude_prompt(
        "/review please",
        &[ImageAttachment {
            data: "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8/5+hHgAHggJ/PchI7wAAAABJRU5ErkJggg==".to_string(),
            mime_type: "image/png".to_string(),
        }],
        &attachments,
    );
    session.send_prompt(prompt).await.expect("prompt");
    wait_for_turn_completed(&mut session).await;
    session
        .send_prompt("plain prompt")
        .await
        .expect("plain prompt");
    wait_for_turn_completed(&mut session).await;
    session.close().await.expect("close");

    let users = recorded_jsonl(&temp, "stdin.jsonl")
        .into_iter()
        .filter(|frame| frame["type"] == "user")
        .collect::<Vec<_>>();
    assert_eq!(users.len(), 2);
    assert_eq!(
        users[0]["message"],
        json!({
            "role": "user",
            "content": [
                {"type":"image","source":{"type":"base64","media_type":"image/png","data":"iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8/5+hHgAHggJ/PchI7wAAAABJRU5ErkJggg=="}},
                {"type":"text","text":"Uploaded file: notes.md\nPath: /home/u/.paseo/uploads/u1/notes.md\nMIME: text/markdown\nSize: 42 bytes"},
                {"type":"text","text":"pasted snippet"},
                {"type":"text","text":"/review please"}
            ]
        })
    );
    assert_eq!(users[0]["parent_tool_use_id"], Value::Null);
    assert_eq!(
        users[1]["message"]["content"],
        json!([{"type":"text","text":"plain prompt"}])
    );
}
