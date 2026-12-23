use crate::fake_claude;
use paseo_agent::{
    ClaudeAgentSession, ClaudeCliLauncher, ClaudeCliLocator, ClaudeControlError,
    ClaudeControlRequest, ClaudeControlRequestInner, ClaudeControlResponsePayload, ClaudeError,
    ClaudeInboundFrame, ClaudeInitializeRequest, ClaudeOutboundFrame, ClaudePermissionMode,
    ClaudeProcessState, ClaudeProtocolError, ClaudeSessionOptions, ClaudeSessionSelection,
    ClaudeWireCodec, FIXED_STREAMING_ARGV_PREFIX, probe_executable_version,
};
use paseo_protocol::{
    AgentPermissionResponse, AgentStreamEvent, AgentTimelineItem, ToolCallDetail, ToolCallStatus,
};
use serde_json::Value;
use std::path::PathBuf;
use std::time::Duration;
use tempfile::TempDir;

const SESSION_ID: &str = "11111111-1111-4111-8111-111111111111";

fn fake_claude_path() -> PathBuf {
    fake_claude::find().expect("fake Claude CLI")
}

fn fake_spec(script: &str) -> (TempDir, paseo_agent::ClaudeCommandSpec) {
    let temp = tempfile::tempdir().expect("tempdir");
    let record = temp.path().join("record");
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
        record.display().to_string(),
    );
    options
        .env
        .insert("PASEO_FAKE_CLAUDE_PARTIAL".to_string(), "1".to_string());
    options.env.insert(
        "PASEO_FAKE_CLAUDE_CHUNK_MODE".to_string(),
        "single".to_string(),
    );
    let spec = ClaudeCliLauncher::new(fake_claude_path())
        .build_spec(&options)
        .expect("launch spec");
    (temp, spec)
}

async fn start_fake(script: &str) -> (TempDir, ClaudeAgentSession) {
    let (temp, spec) = fake_spec(script);
    let session = tokio::time::timeout(Duration::from_secs(2), ClaudeAgentSession::start(spec))
        .await
        .expect("session start timed out")
        .expect("session start");
    (temp, session)
}

async fn next_event(session: &mut ClaudeAgentSession) -> AgentStreamEvent {
    tokio::time::timeout(Duration::from_secs(2), session.next_event())
        .await
        .expect("timed out waiting for agent event")
        .expect("event stream closed unexpectedly")
}

fn event_type(event: &AgentStreamEvent) -> &'static str {
    match event {
        AgentStreamEvent::ThreadStarted { .. } => "thread_started",
        AgentStreamEvent::TurnStarted { .. } => "turn_started",
        AgentStreamEvent::TurnCompleted { .. } => "turn_completed",
        AgentStreamEvent::TurnFailed { .. } => "turn_failed",
        AgentStreamEvent::TurnCanceled { .. } => "turn_canceled",
        AgentStreamEvent::Timeline { .. } => "timeline",
        AgentStreamEvent::PermissionRequested { .. } => "permission_requested",
        AgentStreamEvent::PermissionResolved { .. } => "permission_resolved",
        AgentStreamEvent::AttentionRequired { .. } => "attention_required",
        AgentStreamEvent::UsageUpdated { .. } => "usage_updated",
        AgentStreamEvent::ModeChanged { .. } => "mode_changed",
        AgentStreamEvent::SessionConfigChanged { .. } => "session_config_changed",
        AgentStreamEvent::SessionMetricsUpdated { .. } => "session_metrics_updated",
        AgentStreamEvent::ProviderSubagentUpserted { .. } => "provider_subagent_upserted",
        AgentStreamEvent::ProviderSubagentTimeline { .. } => "provider_subagent_timeline",
        AgentStreamEvent::BackgroundWorkChanged { .. } => "background_work_changed",
    }
}

async fn collect_until(session: &mut ClaudeAgentSession, wanted: &str) -> Vec<AgentStreamEvent> {
    let mut events = Vec::new();
    loop {
        let event = next_event(session).await;
        let done = event_type(&event) == wanted;
        events.push(event);
        if done {
            return events;
        }
    }
}

fn timeline_texts(events: &[AgentStreamEvent]) -> Vec<String> {
    events
        .iter()
        .filter_map(|event| match event {
            AgentStreamEvent::Timeline { item, .. } => match &**item {
                AgentTimelineItem::AssistantMessage { text, .. } => {
                    Some(format!("assistant:{text}"))
                }
                AgentTimelineItem::Reasoning { text } => Some(format!("reasoning:{text}")),
                AgentTimelineItem::ToolCall { status, .. } => Some(format!("tool:{status:?}")),
                AgentTimelineItem::Error { message } => Some(format!("error:{message}")),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

fn read_stdin_lines(temp: &TempDir) -> Vec<Value> {
    let path = temp.path().join("record/stdin.jsonl");
    std::fs::read_to_string(path)
        .expect("fake stdin recording")
        .lines()
        .map(|line| serde_json::from_str(line).expect("recorded stdin JSON"))
        .collect()
}

async fn wait_for_stdin_containing(temp: &TempDir, needle: &str) {
    let path = temp.path().join("record/stdin.jsonl");
    loop {
        if let Ok(recorded) = std::fs::read_to_string(&path)
            && recorded.contains(needle)
        {
            return;
        }
        tokio::task::yield_now().await;
    }
}

async fn wait_for_fake_stdin_eof(temp: &TempDir) {
    let path = temp.path().join("record/stdin-eof.txt");
    tokio::time::timeout(Duration::from_secs(1), yield_until_exists(&path))
        .await
        .expect("fake Claude stdin did not reach EOF");
}

#[test]
fn codec_handles_byte_boundaries_and_multiple_lines_per_chunk() {
    let fixture = include_str!("../../../../tests/fixtures/claude/assistant-result-success.jsonl");
    let mut codec = ClaudeWireCodec::new();
    let mut byte_at_a_time = Vec::new();
    for byte in fixture.as_bytes() {
        byte_at_a_time.extend(codec.feed_chunk(&[*byte]).expect("byte chunk"));
    }
    assert_eq!(byte_at_a_time.len(), 2);

    let mut codec = ClaudeWireCodec::new();
    let one_chunk = codec
        .feed_chunk(fixture.as_bytes())
        .expect("single multi-line chunk");
    assert_eq!(one_chunk.len(), 2);
    assert!(matches!(&one_chunk[0], ClaudeInboundFrame::Assistant(_)));
    assert!(matches!(&one_chunk[1], ClaudeInboundFrame::Result(_)));
    assert_eq!(byte_at_a_time, one_chunk);
}

#[test]
fn codec_keeps_partial_lines_across_multi_line_reads() {
    let mut codec = ClaudeWireCodec::new();
    assert!(codec.feed_chunk(br#"{"type":"fir"#).unwrap().is_empty());
    let frames = codec
        .feed_chunk(b"st\"}\r\n\n{\"type\":\"second\"}\n{\"type\":\"thi")
        .unwrap();
    assert!(matches!(
        frames.as_slice(),
        [ClaudeInboundFrame::UnknownMessage(a), ClaudeInboundFrame::UnknownMessage(b)]
            if a["type"] == "first" && b["type"] == "second"
    ));
    let frames = codec.feed_chunk(b"rd\"}\n").unwrap();
    assert!(matches!(
        frames.as_slice(),
        [ClaudeInboundFrame::UnknownMessage(c)] if c["type"] == "third"
    ));
}

#[test]
fn golden_stream_and_tool_frames_decode_as_typed_frames() {
    let stream_fixture =
        include_str!("../../../../tests/fixtures/claude/stream-event-partial.jsonl");
    let frames = ClaudeWireCodec::new()
        .feed_chunk(stream_fixture.as_bytes())
        .expect("stream fixture decodes");
    assert_eq!(frames.len(), 7);
    assert!(
        frames
            .iter()
            .all(|frame| matches!(frame, ClaudeInboundFrame::StreamEvent(_)))
    );

    let tool_fixture = include_str!("../../../../tests/fixtures/claude/tool-use-user-result.jsonl");
    let frames = ClaudeWireCodec::new()
        .feed_chunk(tool_fixture.as_bytes())
        .expect("tool fixture decodes");
    assert!(matches!(&frames[0], ClaudeInboundFrame::Assistant(_)));
    assert!(matches!(&frames[1], ClaudeInboundFrame::User(_)));
}

#[test]
fn result_user_message_uuids_are_optional_and_plural() {
    let untagged = br#"{"type":"result","subtype":"success","is_error":false,"result":"done","uuid":"result-1","session_id":"session-1"}
"#;
    let mut codec = ClaudeWireCodec::new();
    let frames = codec.feed_chunk(untagged).expect("untagged result decodes");
    assert_eq!(frames.len(), 1);
    assert!(matches!(
        &frames[0],
        ClaudeInboundFrame::Result(result)
            if result.user_message_uuid.is_none()
                && result.user_message_uuids.is_empty()
                && !result.user_message_uuids_present
    ));

    let tagged = br#"{"type":"result","subtype":"success","is_error":false,"result":"done","uuid":"result-2","session_id":"session-1","user_message_uuid":"turn-1","user_message_uuids":["turn-1","turn-2"]}
"#;
    let mut codec = ClaudeWireCodec::new();
    let frames = codec.feed_chunk(tagged).expect("plural result decodes");
    assert_eq!(frames.len(), 1);
    assert!(matches!(
        &frames[0],
        ClaudeInboundFrame::Result(result)
            if result.user_message_uuid.as_deref() == Some("turn-1")
                && result.user_message_uuids
                    == vec!["turn-1".to_string(), "turn-2".to_string()]
                && result.user_message_uuids_present
    ));

    let explicit_empty = br#"{"type":"result","subtype":"success","is_error":false,"result":"done","uuid":"result-3","session_id":"session-1","user_message_uuid":"turn-1","user_message_uuids":[]}
"#;
    let mut codec = ClaudeWireCodec::new();
    let frames = codec
        .feed_chunk(explicit_empty)
        .expect("explicit empty plural result decodes");
    assert_eq!(frames.len(), 1);
    assert!(matches!(
        &frames[0],
        ClaudeInboundFrame::Result(result)
            if result.user_message_uuid.as_deref() == Some("turn-1")
                && result.user_message_uuids.is_empty()
                && result.user_message_uuids_present
    ));
}

#[test]
fn codec_rejects_transport_corruption_explicitly() {
    let mut codec = ClaudeWireCodec::new();
    let recovered = codec
        .feed_chunk(b"{\"type\":\"before\"}\n{not-json\n  \n{\"type\":\"after\"}\n")
        .unwrap();
    assert_eq!(recovered.len(), 2);
    assert!(
        codec
            .feed_chunk(b"{\"type\":\"control_response\"}\n")
            .is_err()
    );
    assert!(matches!(
        codec.feed_chunk(b"{}\n").expect_err("poisoned codec"),
        ClaudeProtocolError::CodecPoisoned
    ));

    let mut codec = ClaudeWireCodec::new();
    assert!(codec.feed_chunk(b"{\xff}\n").unwrap().is_empty());
    assert_eq!(
        codec
            .feed_chunk(b"{\"type\":\"keep_alive\"}\n")
            .unwrap()
            .len(),
        1
    );

    let mut codec = ClaudeWireCodec::with_max_line_bytes(4);
    let oversized = codec.feed_chunk(b"12345\n").expect_err("oversized line");
    assert!(matches!(
        oversized,
        ClaudeProtocolError::OversizedLine { .. }
    ));

    for residual in [b"  \t".as_slice(), b"{not-json", b"\xff"] {
        let mut codec = ClaudeWireCodec::new();
        assert!(codec.feed_chunk(residual).unwrap().is_empty());
        assert!(codec.finish_eof().unwrap().is_empty());
    }
}

#[test]
fn codec_decodes_final_result_without_newline_once() {
    let mut codec = ClaudeWireCodec::new();
    let line = br#"{"type":"result","subtype":"success","is_error":false,"result":"done","uuid":"result-1","session_id":"session-1"}"#;
    assert!(codec.feed_chunk(line).unwrap().is_empty());
    assert!(matches!(
        codec.finish_eof().unwrap().as_slice(),
        [ClaudeInboundFrame::Result(_)]
    ));
    assert!(codec.finish_eof().unwrap().is_empty());
}

#[test]
fn codec_preserves_frames_on_both_sides_of_invalid_utf8() {
    let mut codec = ClaudeWireCodec::new();
    let frames = codec
        .feed_chunk(b"{\"type\":\"before\"}\n\xff\n{\"type\":\"after\"}\n")
        .unwrap();
    assert!(matches!(
        frames.as_slice(),
        [ClaudeInboundFrame::UnknownMessage(a), ClaudeInboundFrame::UnknownMessage(b)]
            if a["type"] == "before" && b["type"] == "after"
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn non_utf8_line_and_final_result_without_newline_complete_turn() {
    let (_temp, mut session) = start_fake("non-utf8-final-result").await;
    session.send_prompt("hello").await.expect("prompt");
    let events = tokio::time::timeout(Duration::from_secs(2), async {
        let mut events = Vec::new();
        while let Some(event) = session.next_event().await {
            events.push(event);
        }
        events
    })
    .await
    .expect("Claude event stream did not close");
    assert!(matches!(
        session.process_state(),
        ClaudeProcessState::Exited {
            code: Some(0),
            signal: None
        }
    ));
    assert!(
        events
            .iter()
            .any(|event| event_type(event) == "turn_completed")
    );
    assert!(
        !events
            .iter()
            .any(|event| event_type(event) == "turn_failed")
    );
    assert!(timeline_texts(&events).contains(&"assistant:Hello world".to_string()));
    session.close().await.expect("close");
}

#[test]
fn golden_control_frames_have_nested_response_correlation() {
    let initialize_line =
        include_str!("../../../../tests/fixtures/claude/initialize-response.jsonl");
    let frame = ClaudeWireCodec::decode_line(initialize_line.trim_end())
        .expect("decode initialize response");
    let ClaudeInboundFrame::ControlResponse(response) = frame else {
        panic!("expected control response");
    };
    assert_eq!(response.response.request_id(), "req-init-0001");

    let encoded = ClaudeWireCodec::encode_outbound(&ClaudeOutboundFrame::ControlRequest(
        ClaudeControlRequest {
            request_id: "req-init-0001".to_string(),
            request: ClaudeControlRequestInner::Initialize(ClaudeInitializeRequest::default()),
        },
    ))
    .expect("encode initialize");
    let value: Value = serde_json::from_str(&encoded).expect("encoded JSON");
    assert_eq!(value["type"], "control_request");
    assert_eq!(value["request_id"], "req-init-0001");
    assert_eq!(value["request"]["subtype"], "initialize");
}

#[test]
fn golden_cancel_async_message_response_contains_cancelled_boolean() {
    let fixture =
        include_str!("../../../../tests/fixtures/claude/cancel-async-message-response.jsonl");
    let frame = ClaudeWireCodec::decode_line(fixture.trim_end())
        .expect("decode cancel_async_message response");
    let ClaudeInboundFrame::ControlResponse(response) = frame else {
        panic!("expected control response");
    };
    let ClaudeControlResponsePayload::Success(success) = response.response else {
        panic!("expected success response");
    };
    assert_eq!(success.request_id, "req-cancel-0001");
    assert_eq!(
        success
            .response
            .as_ref()
            .and_then(|response| response.get("cancelled"))
            .and_then(Value::as_bool),
        Some(true)
    );
}

#[test]
fn launcher_preserves_fixed_prefix_and_never_adds_bypass_or_print() {
    let (_temp, spec) = fake_spec("stream");
    let fixed = FIXED_STREAMING_ARGV_PREFIX
        .iter()
        .map(|value| value.to_string())
        .collect::<Vec<_>>();
    assert_eq!(&spec.args[..fixed.len()], fixed.as_slice());
    assert!(!spec.args.iter().any(|arg| arg == "--print"));
    assert!(
        !spec
            .args
            .iter()
            .any(|arg| arg == "--dangerously-skip-permissions")
    );
    let model = spec.args.iter().position(|arg| arg.starts_with("--model"));
    assert_eq!(model, None);
    let permission_tool = spec
        .args
        .iter()
        .position(|arg| arg == "--permission-prompt-tool=stdio")
        .expect("stdio permission prompt tool flag");
    let permission_mode = spec
        .args
        .iter()
        .position(|arg| arg == "--permission-mode=default")
        .expect("permission mode flag in the SDK's joined form");
    assert!(permission_tool < permission_mode);
    assert!(
        spec.args
            .iter()
            .any(|arg| arg == "--include-partial-messages")
    );
    assert_eq!(
        spec.env.get("CLAUDE_AGENT_SDK_VERSION").map(String::as_str),
        Some("0.3.326")
    );
}

#[test]
fn permission_prompt_tool_uses_sdk_argv_order_after_model() {
    let temp = tempfile::tempdir().expect("tempdir");
    let options = ClaudeSessionOptions {
        cwd: temp.path().to_path_buf(),
        model: Some("claude-sonnet-4-5".to_string()),
        permission_mode: Some(ClaudePermissionMode::Default),
        session: ClaudeSessionSelection::Resume(SESSION_ID.to_string()),
        ..ClaudeSessionOptions::default()
    };
    let spec = ClaudeCliLauncher::new(fake_claude_path())
        .build_spec(&options)
        .expect("spec");
    let position = |needle: &str| {
        spec.args
            .iter()
            .position(|arg| arg == needle)
            .unwrap_or_else(|| panic!("missing {needle}: {:?}", spec.args))
    };
    let model = position("--model=claude-sonnet-4-5");
    let prompt_tool = position("--permission-prompt-tool=stdio");
    let resume = position(&format!("--resume={SESSION_ID}"));
    let permission_mode = position("--permission-mode=default");
    assert!(model < prompt_tool, "{:?}", spec.args);
    assert!(prompt_tool < resume, "{:?}", spec.args);
    assert!(prompt_tool < permission_mode, "{:?}", spec.args);
}

#[tokio::test(flavor = "current_thread")]
async fn locator_probes_version_with_direct_child_process() {
    let probe = ClaudeCliLocator::with_executable(fake_claude_path())
        .probe_version()
        .await
        .expect("version probe");
    assert_eq!(probe.version.as_deref(), Some("2.1.326"));
    assert!(probe.version_output.contains("Claude Code"));
}

#[tokio::test(flavor = "current_thread")]
async fn locator_probe_uses_child_output_and_cancels_descendant_held_pipes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let copied = temp.path().join(format!(
        "paseo-agent-fake-claude-version-descendant-hold{}",
        std::env::consts::EXE_SUFFIX
    ));
    std::fs::copy(fake_claude_path(), &copied).expect("copy fake claude");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&copied)
            .expect("copied fake metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&copied, permissions).expect("copied fake permissions");
    }

    let probe_timeout = Duration::from_millis(300);
    let started = std::time::Instant::now();
    let probe = tokio::time::timeout(
        Duration::from_secs(1),
        ClaudeCliLocator::with_executable(copied)
            .with_probe_timeout(probe_timeout)
            .probe_version(),
    )
    .await
    .expect("descendant-held pipes must not hang the probe")
    .expect("probe should use output already written by the exited child");
    assert_eq!(probe.version.as_deref(), Some("2.1.326"));
    assert!(
        started.elapsed() < probe_timeout,
        "unfinished pipe readers were not cancelled promptly after child exit"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn initialize_error_control_response_is_structured() {
    let (_temp, spec) = fake_spec("initialize-error");
    let error = match ClaudeAgentSession::start(spec).await {
        Err(error) => error,
        Ok(mut session) => {
            session.close().await.expect("close unexpected success");
            panic!("initialize error must fail startup");
        }
    };
    let remote = matches!(
        &error,
        ClaudeError::Control(ClaudeControlError::Remote {
            error_code: Some(error_code),
            ..
        }) if error_code.as_str() == "fake_initialize_error"
    );
    assert!(remote, "{error}");
}

#[tokio::test(flavor = "current_thread")]
async fn initialize_handshake_timeout_is_returned_and_start_cleans_up() {
    let (_temp, mut spec) = fake_spec("initialize-silent");
    spec.env
        .insert("PASEO_FAKE_CLAUDE_HOLD_MS".to_string(), "10000".to_string());
    let start = tokio::time::timeout(
        Duration::from_secs(2),
        ClaudeAgentSession::start_with_initialize_timeout(spec, Duration::from_millis(250)),
    )
    .await
    .expect("startup must be bounded when initialize never replies");
    let error = match start {
        Err(error) => error,
        Ok(mut session) => {
            session.close().await.expect("close unexpected success");
            panic!("silent initialize must not start successfully");
        }
    };
    assert!(
        matches!(&error, ClaudeError::InitializeTimeout { .. }),
        "{error}"
    );
}

#[test]
fn fake_partial_frames_require_launch_flag_and_respect_env_override() {
    use std::io::Write;
    use std::process::{Command, Stdio};

    for script in ["stream", "stream-tool", "context-usage"] {
        for (flag, partial, expected) in
            [(true, "1", true), (false, "1", false), (true, "0", false)]
        {
            let (_temp, mut spec) = fake_spec(script);
            if !flag {
                spec.args.retain(|arg| arg != "--include-partial-messages");
            }
            let mut child = Command::new(spec.program)
                .args(spec.args)
                .current_dir(spec.cwd)
                .envs(spec.env)
                .env("PASEO_FAKE_CLAUDE_PARTIAL", partial)
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .spawn()
                .expect("launch fake Claude");
            child
                .stdin
                .take()
                .unwrap()
                .write_all(
                    br#"{"type":"control_request","request_id":"init","request":{"subtype":"initialize"}}
{"type":"user","uuid":"prompt","message":{"role":"user","content":"hello"}}
"#,
                )
                .expect("write prompt");
            let output = child.wait_with_output().expect("fake output");
            assert!(output.status.success());
            let frames: Vec<Value> = String::from_utf8(output.stdout)
                .unwrap()
                .lines()
                .map(|line| serde_json::from_str(line).unwrap())
                .collect();
            let has = |kind: &str| frames.iter().any(|frame| frame["type"] == kind);
            assert_eq!(
                has("stream_event"),
                expected,
                "{script} flag={flag} env={partial}"
            );
            assert!(has("assistant") && has("result"), "{frames:?}");
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn streaming_flow_translates_partial_text_reasoning_and_result() {
    let (_temp, mut session) = start_fake("stream").await;
    session.send_prompt("Say hello").await.expect("prompt");
    let events = collect_until(&mut session, "turn_completed").await;
    assert!(events.iter().any(|event| matches!(event, AgentStreamEvent::ThreadStarted { session_id, .. } if session_id == SESSION_ID)));
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentStreamEvent::TurnStarted { .. }))
    );
    let texts = timeline_texts(&events);
    assert!(texts.contains(&"assistant:Hello".to_string()), "{texts:?}");
    assert!(texts.contains(&"assistant: world".to_string()), "{texts:?}");
    assert!(
        texts.contains(&"reasoning:short reasoning".to_string()),
        "{texts:?}"
    );
    let completed = events.iter().find_map(|event| match event {
        AgentStreamEvent::TurnCompleted { usage, .. } => usage.clone(),
        _ => None,
    });
    assert_eq!(completed.and_then(|usage| usage.output_tokens), Some(2.0));
    assert_eq!(session.session_id().as_deref(), Some(SESSION_ID));
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn fake_metrics_include_turn_cost_only_after_the_first_result() {
    let (_temp, mut session) = start_fake("metrics").await;
    let mut expected = serde_json::json!([
        {"label": "Model", "value": "claude-sonnet-4-5"},
        {"label": "Elapsed", "value": "9.0s"},
        {"label": "Model time", "value": "6.0s"},
        {"label": "TTFT", "value": "0.8s"},
        {"label": "Steps", "value": "3"},
        {"label": "Tokens", "value": "1.0K ↑ · 600 ↓"},
        {"label": "Cache", "value": "60%", "tone": "ok"}
    ]);
    for prompt in ["first", "second"] {
        if prompt == "second" {
            expected
                .as_array_mut()
                .expect("rows")
                .push(serde_json::json!({"label": "Cost", "value": "$0.050"}));
        }
        session.send_prompt(prompt).await.expect("prompt");
        let events = collect_until(&mut session, "turn_completed").await;
        let completed = serde_json::to_value(events.last()).expect("completion");
        assert_eq!(completed["metrics"], expected);
    }
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn second_prompt_in_one_stream_session_retains_partial_output() {
    let (_temp, mut session) = start_fake("stream").await;
    session.send_prompt("first").await.expect("first prompt");
    let first_events = collect_until(&mut session, "turn_completed").await;
    let first_texts = timeline_texts(&first_events);
    assert!(
        first_texts.contains(&"assistant:Hello".to_string()),
        "first-turn baseline partials: {first_texts:?}"
    );

    session.send_prompt("second").await.expect("second prompt");
    let second_events = collect_until(&mut session, "turn_completed").await;
    let second_texts = timeline_texts(&second_events);
    assert!(
        second_texts.contains(&"assistant:Hello".to_string()),
        "second-turn partial stream output must not be discarded as a replay: {second_texts:?}"
    );
    assert!(
        second_texts.contains(&"assistant: world".to_string()),
        "second-turn partial stream output must include both deltas: {second_texts:?}"
    );
    assert!(
        second_texts.contains(&"reasoning:short reasoning".to_string()),
        "second-turn reasoning partials must also survive replay filtering: {second_texts:?}"
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn subagent_timeline_is_separate_and_background_shell_can_stop_after_turn() {
    use paseo_protocol::ProviderSubagentStatus;

    let (temp, mut session) = start_fake("subagents").await;
    assert_eq!(
        read_stdin_lines(&temp)[0]["request"],
        serde_json::json!({
            "subtype":"initialize","forwardSubagentText":true,"perTaskStopAffordance":true,
            "hooks":{
                "PreToolUse":[{"hookCallbackIds":["hook_0"]}],
                "PostToolUse":[{"hookCallbackIds":["hook_1"]}],
                "SubagentStop":[{"hookCallbackIds":["hook_2"]}],
                "Stop":[{"hookCallbackIds":["hook_3"]}]
            }
        })
    );
    session.send_prompt("inspect files").await.expect("prompt");
    let events = collect_until(&mut session, "turn_completed").await;
    let parent = timeline_texts(&events);
    assert!(
        parent
            .iter()
            .any(|text| text == "assistant:Parent finished")
    );
    assert!(
        !parent
            .iter()
            .any(|text| text.contains("Child found README.md"))
    );
    let upserts = events
        .iter()
        .filter_map(|event| match event {
            AgentStreamEvent::ProviderSubagentUpserted { subagent, .. }
                if subagent.id == "toolu_task_1" =>
            {
                Some(subagent)
            }
            _ => None,
        })
        .collect::<Vec<_>>();
    let mut statuses = upserts.iter().map(|s| s.status).collect::<Vec<_>>();
    statuses.dedup();
    assert_eq!(
        statuses,
        [
            ProviderSubagentStatus::Running,
            ProviderSubagentStatus::Completed
        ]
    );
    let mut running = upserts
        .iter()
        .filter(|s| s.status == ProviderSubagentStatus::Running);
    let first = running.next().expect("initial running descriptor");
    let last = running.next_back().expect("updated running descriptor");
    assert_ne!(first.subtitle, last.subtitle);
    assert!(
        last.subtitle
            .as_deref()
            .is_some_and(|subtitle| subtitle.ends_with("claude-sonnet-4-5 · Extra High")),
        "running subtitle: {:?}",
        last.subtitle
    );
    assert!(events.iter().any(|event| matches!(event,
        AgentStreamEvent::ProviderSubagentTimeline {
            subagent_id, item: AgentTimelineItem::AssistantMessage { text, .. }, ..
        } if subagent_id == "toolu_task_1" && text == "Child found README.md"
    )));
    let shell = events
        .iter()
        .find_map(|event| match event {
            AgentStreamEvent::BackgroundWorkChanged { items, .. } => items.first(),
            _ => None,
        })
        .expect("background shell");
    assert_eq!(shell.task_id, "bash-1");
    assert_eq!(shell.kind, "shell");
    assert_eq!(shell.command.as_deref(), Some("sleep 20"));
    assert_eq!(shell.description.as_deref(), Some("Wait briefly"));
    assert!(shell.can_stop);
    for id in ["observe-child", "observe-stop"] {
        let needle = format!(r#""request_id":"{id}""#);
        tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_stdin_containing(&temp, &needle),
        )
        .await
        .expect("hook response");
        assert!(read_stdin_lines(&temp).contains(&serde_json::json!({
            "type":"control_response","response":{"subtype":"success","request_id":id,"response":{}}
        })));
    }

    session
        .control()
        .stop_task(&shell.task_id)
        .await
        .expect("stop shell");
    let updates = collect_until(&mut session, "background_work_changed").await;
    assert!(
        matches!(updates.last(), Some(AgentStreamEvent::BackgroundWorkChanged { items, .. }) if items.is_empty())
    );
    assert!(!session.can_stop_runtime(), "Stop reported a session cron");
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn stop_waits_for_matching_notification_after_ack() {
    for status in ["stopped", "completed", "failed"] {
        let (temp, mut session) = start_fake("stop-gated").await;
        let stop = session.control().stop_task("shell");
        tokio::pin!(stop);
        // The fake sends this inventory after the ack and an unrelated stop.
        collect_until(&mut session, "background_work_changed").await;
        tokio::select! {
            biased;
            result = &mut stop => panic!("stop resolved before notification: {result:?}"),
            _ = tokio::task::yield_now() => {}
        }
        assert_eq!(
            session.control().stop_task("shell").await.unwrap_err(),
            "Stop is already pending"
        );
        let release = temp.path().join("record/release");
        std::fs::write(release.with_extension("tmp"), status).unwrap();
        std::fs::rename(release.with_extension("tmp"), release).unwrap();
        let result = tokio::time::timeout(Duration::from_secs(2), stop)
            .await
            .expect("stop hung after notification");
        if status == "stopped" {
            result.unwrap();
        } else {
            assert_eq!(
                result.unwrap_err(),
                format!("Background work stop: {status}")
            );
        }
        session.close().await.expect("close");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn stop_fails_when_session_drops_after_ack() {
    let (_temp, mut session) = start_fake("stop-gated").await;
    let stop = session.control().stop_task("shell");
    collect_until(&mut session, "background_work_changed").await;
    drop(session);
    assert_eq!(
        stop.await.unwrap_err(),
        "Background work stop: connection lost"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn streaming_tool_input_is_updated_before_tool_completion() {
    let (_temp, mut session) = start_fake("stream-tool").await;
    session.send_prompt("run echo").await.expect("prompt");
    let events = collect_until(&mut session, "turn_completed").await;
    let tool_calls = events
        .iter()
        .filter_map(|event| match event {
            AgentStreamEvent::Timeline { item, .. } => match &**item {
                AgentTimelineItem::ToolCall { status, detail, .. } => Some((status, detail)),
                _ => None,
            },
            _ => None,
        })
        .collect::<Vec<_>>();
    assert!(
        tool_calls
            .iter()
            .filter(|(status, _)| **status == ToolCallStatus::Running)
            .count()
            >= 2,
        "expected initial and incrementally updated running tool calls: {tool_calls:?}"
    );
    assert!(tool_calls.iter().any(|(status, detail)| {
        **status == ToolCallStatus::Running
            && matches!(*detail, ToolCallDetail::Shell { command, .. } if command.as_str() == "echo hi")
    }));
    assert!(
        tool_calls
            .iter()
            .any(|(status, _)| **status == ToolCallStatus::Completed)
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn permission_allow_writes_exact_wire_result_and_completes_tool() {
    let (temp, mut session) = start_fake("permission-allow").await;
    session.send_prompt("run true").await.expect("prompt");
    let initial_events = collect_until(&mut session, "permission_requested").await;
    let request_id = initial_events
        .iter()
        .find_map(|event| match event {
            AgentStreamEvent::PermissionRequested { request, .. } => Some(request.id.clone()),
            _ => None,
        })
        .expect("permission id");
    session
        .respond_permission(
            &request_id,
            AgentPermissionResponse::Allow {
                selected_action_id: None,
                updated_input: None,
                updated_permissions: None,
            },
        )
        .await
        .expect("allow permission");
    let mut events = initial_events;
    events.extend(collect_until(&mut session, "turn_completed").await);
    assert!(events.iter().any(|event| matches!(
        event,
        AgentStreamEvent::PermissionResolved {
            resolution: AgentPermissionResponse::Allow { .. },
            ..
        }
    )));
    let texts = timeline_texts(&events);
    assert!(
        texts.contains(&format!("tool:{:?}", ToolCallStatus::Running)),
        "{texts:?}"
    );
    assert!(
        texts.contains(&format!("tool:{:?}", ToolCallStatus::Completed)),
        "{texts:?}"
    );

    session.close().await.expect("close");
    let stdin = read_stdin_lines(&temp);
    let permission_response = stdin
        .iter()
        .find(|frame| {
            frame["type"] == "control_response"
                && frame["response"]["request_id"] == "req-perm-0001"
        })
        .expect("permission response in stdin recording");
    assert_eq!(
        permission_response["response"]["response"]["behavior"],
        "allow"
    );
    assert_eq!(
        permission_response["response"]["response"]["updatedInput"]["command"],
        "true"
    );
    assert_eq!(
        permission_response["response"]["response"]["toolUseID"],
        "toolu_fake000000000000000001"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn initialize_pending_permission_redelivery_is_registered() {
    let (_temp, mut session) = start_fake("pending-permission").await;
    let event = next_event(&mut session).await;
    let request_id = match event {
        AgentStreamEvent::PermissionRequested { request, .. } => request.id.clone(),
        other => panic!(
            "expected redelivered permission request, got {}",
            event_type(&other)
        ),
    };
    session
        .respond_permission(
            &request_id,
            AgentPermissionResponse::Allow {
                selected_action_id: None,
                updated_input: None,
                updated_permissions: None,
            },
        )
        .await
        .expect("answer redelivered permission");
    collect_until(&mut session, "permission_resolved").await;
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn redelivered_in_flight_permission_does_not_create_second_public_id() {
    let (_temp, mut session) = start_fake("pending-permission-duplicate").await;
    let first = next_event(&mut session).await;
    let request_id = match &first {
        AgentStreamEvent::PermissionRequested { request, .. } => request.id.clone(),
        other => panic!(
            "expected redelivered permission request, got {}",
            event_type(other)
        ),
    };
    session
        .respond_permission(
            &request_id,
            AgentPermissionResponse::Allow {
                selected_action_id: None,
                updated_input: None,
                updated_permissions: None,
            },
        )
        .await
        .expect("allow permission");
    let mut events = vec![first];
    events.extend(collect_until(&mut session, "permission_resolved").await);
    let permission_requests = events
        .iter()
        .filter(|event| matches!(event, AgentStreamEvent::PermissionRequested { .. }))
        .count();
    assert_eq!(
        permission_requests, 1,
        "redelivery must not create a second prompt: {events:?}"
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn permission_redelivery_during_blocked_response_write_is_deduplicated() {
    let (_temp, mut spec) = fake_spec("permission-write-block");
    spec.env
        .insert("PASEO_FAKE_CLAUDE_HOLD_MS".to_string(), "5000".to_string());
    let mut session = tokio::time::timeout(Duration::from_secs(2), ClaudeAgentSession::start(spec))
        .await
        .expect("session start timed out")
        .expect("session start");
    session.send_prompt("run true").await.expect("prompt");
    let initial_events = collect_until(&mut session, "permission_requested").await;
    let request_id = initial_events
        .iter()
        .find_map(|event| match event {
            AgentStreamEvent::PermissionRequested { request, .. } => Some(request.id.clone()),
            _ => None,
        })
        .expect("permission id");

    let response = tokio::time::timeout(
        Duration::from_secs(2),
        session.respond_permission(
            &request_id,
            AgentPermissionResponse::Allow {
                selected_action_id: None,
                updated_input: None,
                updated_permissions: None,
            },
        ),
    )
    .await
    .expect("blocked permission response write was not cancelled");
    assert!(
        response.is_err(),
        "the pipe-blocked permission response must settle with an error"
    );

    let events = collect_until(&mut session, "turn_failed").await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentStreamEvent::PermissionRequested { .. })),
        "redelivery while the response write was in flight must not publish a second prompt: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentStreamEvent::PermissionResolved { .. }))
            .count(),
        1,
        "the in-flight permission must be released exactly once: {events:?}"
    );
    tokio::time::timeout(Duration::from_secs(1), session.close())
        .await
        .expect("teardown timed out after blocked permission response")
        .expect("close after blocked permission response");
}

#[tokio::test(flavor = "current_thread")]
async fn dropped_permission_response_write_is_owned_until_settle_and_retryable() {
    let (temp, mut session) = start_fake("permission-write-pause").await;
    session.send_prompt("run true").await.expect("prompt");
    let initial_events = collect_until(&mut session, "permission_requested").await;
    let request_id = initial_events
        .iter()
        .find_map(|event| match event {
            AgentStreamEvent::PermissionRequested { request, .. } => Some(request.id.clone()),
            _ => None,
        })
        .expect("permission id");
    let permission_response = AgentPermissionResponse::Allow {
        selected_action_id: None,
        updated_input: None,
        updated_permissions: None,
    };

    let first = tokio::time::timeout(
        Duration::from_millis(50),
        session.respond_permission(&request_id, permission_response.clone()),
    )
    .await;
    assert!(
        first.is_err(),
        "the large response must remain blocked while the fake CLI is not reading stdin"
    );

    tokio::time::timeout(
        Duration::from_secs(2),
        session.respond_permission(&request_id, permission_response),
    )
    .await
    .expect("idempotent retry timed out")
    .expect("idempotent retry must join the transport-owned write");
    let events = collect_until(&mut session, "turn_completed").await;
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentStreamEvent::PermissionResolved { .. }))
            .count(),
        1,
        "the transport-owned permission response must resolve exactly once: {events:?}"
    );
    session.close().await.expect("close");

    let stdin = read_stdin_lines(&temp);
    assert_eq!(
        stdin
            .iter()
            .filter(|frame| {
                frame["type"] == "control_response"
                    && frame["response"]["request_id"] == "req-perm-0001"
            })
            .count(),
        1,
        "an idempotent retry must not write a second control response: {stdin:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn permission_deny_writes_message_and_surfaces_failed_tool_and_turn() {
    let (temp, mut session) = start_fake("permission-deny").await;
    session.send_prompt("run true").await.expect("prompt");
    let events = collect_until(&mut session, "permission_requested").await;
    let request_id = events
        .iter()
        .find_map(|event| match event {
            AgentStreamEvent::PermissionRequested { request, .. } => Some(request.id.clone()),
            _ => None,
        })
        .expect("permission id");
    session
        .respond_permission(
            &request_id,
            AgentPermissionResponse::Deny {
                selected_action_id: None,
                message: Some("do not run".to_string()),
                interrupt: Some(false),
            },
        )
        .await
        .expect("deny permission");
    let events = collect_until(&mut session, "turn_failed").await;
    let texts = timeline_texts(&events);
    assert!(
        texts.contains(&format!("tool:{:?}", ToolCallStatus::Failed)),
        "{texts:?}"
    );
    session.close().await.expect("close");
    let stdin = read_stdin_lines(&temp);
    let permission_response = stdin
        .iter()
        .find(|frame| {
            frame["type"] == "control_response"
                && frame["response"]["request_id"] == "req-perm-0001"
        })
        .expect("permission response in stdin recording");
    assert_eq!(
        permission_response["response"]["response"]["behavior"],
        "deny"
    );
    assert_eq!(
        permission_response["response"]["response"]["message"],
        "do not run"
    );
    assert_eq!(
        permission_response["response"]["response"]["interrupt"],
        false
    );
}

#[tokio::test(flavor = "current_thread")]
async fn interrupt_orderings_settle_once_and_preserve_the_replacement_turn() {
    for script in [
        "interrupt",
        "interrupt-early-result",
        "interrupt-stale-abort",
        "interrupt-late-active-result",
        "interrupt-cancel-queued-dynamic",
    ] {
        let (_temp, mut session) = start_fake(script).await;
        let first = session.send_prompt("first").await.expect("prompt");
        let mut events = collect_until(&mut session, "turn_started").await;
        if script == "interrupt-cancel-queued-dynamic" {
            let queued = session.steer("withdraw me").await.expect("queued steer");
            let receipt = session.interrupt(true).await.expect("interrupt");
            assert_eq!(receipt.cancelled, Some(vec![queued]));
        } else {
            session.interrupt(false).await.expect("interrupt");
        }
        let terminal = if script == "interrupt-late-active-result" {
            ("turn_completed", Some(first.as_str()))
        } else {
            ("turn_canceled", None)
        };
        events.extend(collect_until(&mut session, terminal.0).await);
        let next = session
            .send_prompt("next")
            .await
            .expect("replacement prompt");
        events.extend(collect_until(&mut session, "turn_completed").await);
        let lifecycle: Vec<_> = events
            .iter()
            .filter_map(|event| match event {
                AgentStreamEvent::TurnStarted { turn_id, .. }
                | AgentStreamEvent::TurnCompleted { turn_id, .. }
                | AgentStreamEvent::TurnFailed { turn_id, .. }
                | AgentStreamEvent::TurnCanceled { turn_id, .. } => {
                    Some((event_type(event), turn_id.as_deref()))
                }
                _ => None,
            })
            .collect();
        // A withdrawn prompt never became a turn. It has no start or terminal of its own.
        assert_eq!(
            lifecycle,
            [
                ("turn_started", None),
                terminal,
                ("turn_started", None),
                ("turn_completed", Some(next.as_str())),
            ],
            "{script}: {events:?}"
        );
        assert!(
            timeline_texts(&events)
                .iter()
                .any(|text| text.starts_with("assistant:")),
            "{script}: {events:?}"
        );
        assert!(
            matches!(session.process_state(), ClaudeProcessState::Ready { .. }),
            "{script}"
        );
        session.close().await.expect("close");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn interrupt_cancel_queued_does_not_kill_process_and_suppresses_trailing_error() {
    let (_temp, mut session) = start_fake("interrupt").await;
    session.send_prompt("work").await.expect("prompt");
    collect_until(&mut session, "turn_started").await;
    let receipt = session.interrupt(true).await.expect("interrupt");
    assert_eq!(receipt.still_queued, Some(Vec::new()));
    assert_eq!(
        receipt.cancelled,
        Some(vec!["queued-user-uuid".to_string()])
    );
    let events = collect_until(&mut session, "turn_canceled").await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. }))
    );

    session
        .send_prompt("still alive")
        .await
        .expect("second prompt");
    collect_until(&mut session, "turn_completed").await;
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn interrupt_cancel_queued_removes_cancelled_prompt_before_receipt_completion() {
    let (_temp, mut session) = start_fake("interrupt-cancel-queued-dynamic").await;
    session.send_prompt("active").await.expect("active prompt");
    collect_until(&mut session, "turn_started").await;
    let queued = session.steer("queued").await.expect("queued steer");
    let receipt = session.interrupt(true).await.expect("interrupt");
    assert_eq!(receipt.cancelled, Some(vec![queued]));
    assert!(
        matches!(session.process_state(), ClaudeProcessState::Ready { .. }),
        "the active interrupt target and the cancelled queued prompt must both be settled: {:?}",
        session.process_state()
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn late_interrupt_after_active_result_never_settles_still_queued_prompt() {
    let (_temp, mut session) = start_fake("interrupt-late-active-result").await;
    session.send_prompt("active").await.expect("active prompt");
    collect_until(&mut session, "turn_started").await;
    let queued = session.steer("queued").await.expect("queued steer");
    let receipt = session.interrupt(true).await.expect("late interrupt");
    assert_eq!(receipt.still_queued, Some(vec![queued]));
    assert!(
        matches!(session.process_state(), ClaudeProcessState::InTurn { .. }),
        "the surviving queued prompt must remain outstanding after the late interrupt: {:?}",
        session.process_state()
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn late_interrupt_after_queued_turn_started_cancels_second_turn() {
    let (_temp, mut session) = start_fake("interrupt-late-queue-started").await;
    session.send_prompt("active").await.expect("active prompt");
    collect_until(&mut session, "turn_started").await;
    let queued = session.steer("queued").await.expect("queued steer");
    let receipt = session.interrupt(true).await.expect("late interrupt");
    assert_eq!(receipt.still_queued, Some(Vec::<String>::new()));
    assert_eq!(receipt.cancelled, Some(Vec::<String>::new()));
    assert!(
        matches!(session.process_state(), ClaudeProcessState::Ready { .. }),
        "the receipt must settle the second turn that was active when Claude handled the interrupt: {:?}",
        session.process_state()
    );
    assert!(
        !receipt
            .still_queued
            .as_ref()
            .is_some_and(|still_queued| still_queued.contains(&queued)),
        "the started second turn must not be reported as still queued"
    );

    let events = collect_until(&mut session, "turn_canceled").await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
        "the started second turn must be canceled rather than failed: {events:?}"
    );
    let unexpected_event =
        tokio::time::timeout(Duration::from_millis(250), session.next_event()).await;
    assert!(
        unexpected_event.is_err(),
        "the trailing interrupted-turn error must be suppressed: {unexpected_event:?}"
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn prompt_behind_interrupt_fifo_is_not_targeted_by_late_receipt() {
    let (temp, mut session) = start_fake("interrupt-delayed-receipt").await;
    session.send_prompt("active").await.expect("active prompt");
    collect_until(&mut session, "turn_started").await;
    let control = session.control().clone();
    let pending_interrupt = tokio::spawn(async move { control.interrupt(true).await });
    tokio::time::timeout(
        Duration::from_secs(1),
        wait_for_stdin_containing(&temp, "\"subtype\":\"interrupt\""),
    )
    .await
    .expect("interrupt request did not reach the fake CLI");

    session
        .send_prompt("behind interrupt")
        .await
        .expect("prompt behind interrupt");
    std::fs::write(
        temp.path().join("record/release-interrupt-receipt"),
        "release",
    )
    .expect("release delayed interrupt receipt");
    collect_until(&mut session, "turn_completed").await;
    let receipt = tokio::time::timeout(Duration::from_secs(2), pending_interrupt)
        .await
        .expect("interrupt receipt timed out")
        .expect("interrupt task")
        .expect("interrupt receipt");
    assert_eq!(receipt.still_queued, Some(Vec::<String>::new()));
    assert_eq!(receipt.cancelled, Some(Vec::<String>::new()));
    assert!(
        matches!(session.process_state(), ClaudeProcessState::InTurn { .. }),
        "the prompt submitted behind the interrupt must remain active: {:?}",
        session.process_state()
    );
    let unexpected_event =
        tokio::time::timeout(Duration::from_millis(100), session.next_event()).await;
    assert!(
        unexpected_event.is_err(),
        "the late receipt must not cancel the behind-interrupt prompt: {unexpected_event:?}"
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn rate_limit_failure_is_released_when_queued_turn_starts_before_interrupt_receipt() {
    let (_temp, mut session) = start_fake("interrupt-rate-limit-queue-started").await;
    let active = session.send_prompt("active").await.expect("active prompt");
    collect_until(&mut session, "turn_started").await;
    let queued = session.steer("queued").await.expect("queued steer");
    let receipt = session.interrupt(true).await.expect("interrupt receipt");
    assert_eq!(receipt.still_queued, Some(Vec::<String>::new()));
    assert_eq!(receipt.cancelled, Some(Vec::<String>::new()));

    let events = collect_until(&mut session, "turn_canceled").await;
    assert!(
        events.iter().any(|event| match event {
            AgentStreamEvent::TurnFailed {
                turn_id: Some(turn_id),
                error,
                ..
            } => turn_id == &active && error.contains("rate limit"),
            _ => false,
        }),
        "the earlier rate-limit failure must be released when the queued turn starts: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentStreamEvent::TurnFailed { .. }))
            .count(),
        1,
        "the interrupt must not turn the queued turn into a second failure: {events:?}"
    );
    assert!(
        !events.iter().any(|event| match event {
            AgentStreamEvent::TurnFailed {
                turn_id: Some(turn_id),
                ..
            } => turn_id == &queued,
            _ => false,
        }),
        "the queued turn must be canceled rather than failed: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
            .count(),
        1,
        "the active queued turn must be canceled exactly once: {events:?}"
    );
    assert!(
        matches!(session.process_state(), ClaudeProcessState::Ready { .. }),
        "both the released failure and canceled queued turn must be settled: {:?}",
        session.process_state()
    );
    let unexpected_event =
        tokio::time::timeout(Duration::from_millis(200), session.next_event()).await;
    assert!(
        unexpected_event.is_err(),
        "the trailing interrupted-turn error must be suppressed: {unexpected_event:?}"
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn rate_limit_failure_is_released_when_tagged_queued_frame_precedes_init_and_receipt() {
    let (_temp, mut session) = start_fake("interrupt-rate-limit-queue-started-preinit").await;
    let active = session.send_prompt("active").await.expect("active prompt");
    collect_until(&mut session, "turn_started").await;
    let queued = session.steer("queued").await.expect("queued steer");
    let receipt = session.interrupt(true).await.expect("interrupt receipt");
    assert_eq!(receipt.still_queued, Some(Vec::<String>::new()));
    assert_eq!(receipt.cancelled, Some(Vec::<String>::new()));

    let events = collect_until(&mut session, "turn_canceled").await;
    let failure_position = events
        .iter()
        .position(|event| match event {
            AgentStreamEvent::TurnFailed {
                turn_id: Some(turn_id),
                error,
                ..
            } => turn_id == &active && error.contains("rate limit"),
            _ => false,
        })
        .expect("the tagged queued frame must release the earlier rate-limit failure");
    let started_position = events
        .iter()
        .position(|event| match event {
            AgentStreamEvent::TurnStarted {
                turn_id: Some(turn_id),
                ..
            } => turn_id == &queued,
            _ => false,
        })
        .expect("the tagged queued frame must open the queued turn with its prompt UUID");
    let canceled_position = events
        .iter()
        .position(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
        .expect("the interrupt receipt must cancel the queued turn");
    assert!(
        failure_position < started_position && started_position < canceled_position,
        "the failure must be released before the receipt is applied: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentStreamEvent::TurnFailed { .. }))
            .count(),
        1,
        "the interrupt must not turn the queued turn into a second failure: {events:?}"
    );
    assert!(
        !events.iter().any(|event| match event {
            AgentStreamEvent::TurnFailed {
                turn_id: Some(turn_id),
                ..
            } => turn_id == &queued,
            _ => false,
        }),
        "the queued turn must be canceled rather than failed: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(event, AgentStreamEvent::TurnStarted { .. }))
            .count(),
        1,
        "the delayed system init must not duplicate the queued turn start: {events:?}"
    );
    assert_eq!(
        events
            .iter()
            .filter(|event| matches!(
                event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(
                        &**item,
                        AgentTimelineItem::AssistantMessage { text, .. } if text.as_str() == "queued"
                    )
            ))
            .count(),
        1,
        "the first pre-init successor must emit its partial output exactly once: {events:?}"
    );
    assert!(
        matches!(session.process_state(), ClaudeProcessState::Ready { .. }),
        "both the released failure and canceled queued turn must be settled: {:?}",
        session.process_state()
    );
    let unexpected_event =
        tokio::time::timeout(Duration::from_millis(200), session.next_event()).await;
    assert!(
        unexpected_event.is_err(),
        "neither a duplicate delayed-init turn start nor a trailing interrupted-turn error must be emitted: {unexpected_event:?}"
    );

    let second_active = session
        .send_prompt("active after preinit")
        .await
        .expect("second active prompt");
    collect_until(&mut session, "turn_started").await;
    let second_queued = session
        .steer("queued after preinit")
        .await
        .expect("second queued steer");
    let second_receipt = session
        .interrupt(true)
        .await
        .expect("second interrupt receipt");
    assert_eq!(second_receipt.still_queued, Some(Vec::<String>::new()));
    assert_eq!(second_receipt.cancelled, Some(Vec::<String>::new()));

    let second_events = collect_until(&mut session, "turn_canceled").await;
    let second_failure_position = second_events
        .iter()
        .position(|event| match event {
            AgentStreamEvent::TurnFailed {
                turn_id: Some(turn_id),
                error,
                ..
            } => turn_id == &second_active && error.contains("rate limit"),
            _ => false,
        })
        .expect("the repeated tagged queued frame must release the second rate-limit failure");
    let second_started_position = second_events
        .iter()
        .position(|event| match event {
            AgentStreamEvent::TurnStarted {
                turn_id: Some(turn_id),
                ..
            } => turn_id == &second_queued,
            _ => false,
        })
        .expect("the repeated tagged queued frame must open the second queued turn");
    let second_canceled_position = second_events
        .iter()
        .position(|event| matches!(event, AgentStreamEvent::TurnCanceled { .. }))
        .expect("the second interrupt receipt must cancel the second queued turn");
    assert!(
        second_failure_position < second_started_position
            && second_started_position < second_canceled_position,
        "the second failure must be released before the second receipt is applied: {second_events:?}"
    );
    assert_eq!(
        second_events
            .iter()
            .filter(|event| matches!(
                event,
                AgentStreamEvent::Timeline { item, .. }
                    if matches!(
                        &**item,
                        AgentTimelineItem::AssistantMessage { text, .. } if text.as_str() == "queued"
                    )
            ))
            .count(),
        1,
        "the repeated pre-init successor must not be dropped by stream replay dedup: {second_events:?}"
    );
    assert_eq!(
        second_events
            .iter()
            .filter(|event| matches!(event, AgentStreamEvent::TurnFailed { .. }))
            .count(),
        1,
        "the second interrupt must not turn its queued turn into a second failure: {second_events:?}"
    );
    assert!(
        matches!(session.process_state(), ClaudeProcessState::Ready { .. }),
        "both repeated released failures and canceled queued turns must be settled: {:?}",
        session.process_state()
    );
    let unexpected_event =
        tokio::time::timeout(Duration::from_millis(200), session.next_event()).await;
    assert!(
        unexpected_event.is_err(),
        "neither a duplicate repeated delayed-init turn start nor a trailing interrupted-turn error must be emitted: {unexpected_event:?}"
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_message_true_removes_prompt_before_control_completion() {
    let (_temp, mut session) = start_fake("cancel-queued-message").await;
    session.send_prompt("active").await.expect("active prompt");
    collect_until(&mut session, "turn_started").await;
    let queued = session.steer("queued").await.expect("queued steer");
    assert!(
        session
            .cancel_message(queued)
            .await
            .expect("cancel queued prompt")
    );
    assert!(
        matches!(session.process_state(), ClaudeProcessState::Ready { .. }),
        "the completed active prompt and cancelled queued prompt must not leave the session in_turn: {:?}",
        session.process_state()
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn interrupt_suppresses_error_result_arriving_before_receipt() {
    let (_temp, mut session) = start_fake("interrupt-early-result").await;
    session.send_prompt("work").await.expect("prompt");
    collect_until(&mut session, "turn_started").await;
    session.interrupt(false).await.expect("interrupt");
    let events = collect_until(&mut session, "turn_canceled").await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
        "early interrupted-turn error must be suppressed: {events:?}"
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn public_control_interrupt_registers_early_result_suppression() {
    let (_temp, mut session) = start_fake("interrupt-early-result").await;
    session.send_prompt("work").await.expect("prompt");
    collect_until(&mut session, "turn_started").await;
    session
        .control()
        .interrupt(false)
        .await
        .expect("public control interrupt");
    let events = collect_until(&mut session, "turn_canceled").await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
        "public control interrupts must share interrupted-turn suppression: {events:?}"
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn failed_interrupt_releases_deferred_error_and_returns_to_ready() {
    let (_temp, mut session) = start_fake("interrupt-error").await;
    session.send_prompt("work").await.expect("prompt");
    collect_until(&mut session, "turn_started").await;
    let error = session
        .interrupt(false)
        .await
        .expect_err("fake interrupt failure must be returned");
    assert!(
        matches!(
            &error,
            ClaudeError::Control(ClaudeControlError::Remote { .. })
        ),
        "{error}"
    );
    let events = collect_until(&mut session, "turn_failed").await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
        "failed interrupt must release the genuine turn error: {events:?}"
    );
    assert!(
        matches!(session.process_state(), ClaudeProcessState::Ready { .. }),
        "released turn failure must restore readiness: {:?}",
        session.process_state()
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn rejected_second_interrupt_preserves_first_turn_cancellation() {
    let (_temp, mut session) = start_fake("interrupt-second-error").await;
    session.send_prompt("work").await.expect("prompt");
    collect_until(&mut session, "turn_started").await;
    session
        .interrupt(false)
        .await
        .expect("first interrupt should be accepted");
    let cancellation_events = collect_until(&mut session, "turn_canceled").await;
    assert!(
        !cancellation_events
            .iter()
            .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. }))
    );

    let error = session
        .interrupt(false)
        .await
        .expect_err("second interrupt should be rejected by the fake CLI");
    assert!(
        matches!(
            &error,
            ClaudeError::Control(ClaudeControlError::Remote { .. })
        ),
        "{error}"
    );
    let unexpected_event =
        tokio::time::timeout(Duration::from_millis(100), session.next_event()).await;
    assert!(
        unexpected_event.is_err(),
        "rejected second interrupt must not release the interrupted turn failure: {unexpected_event:?}"
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn interrupt_cancels_pending_permission_and_late_response_is_rejected() {
    let (temp, mut session) = start_fake("permission-cancel").await;
    session
        .send_prompt("needs permission")
        .await
        .expect("prompt");
    let events = collect_until(&mut session, "permission_requested").await;
    let request_id = events
        .iter()
        .find_map(|event| match event {
            AgentStreamEvent::PermissionRequested { request, .. } => Some(request.id.clone()),
            _ => None,
        })
        .expect("permission id");
    session.interrupt(false).await.expect("interrupt");
    let interrupt_events = collect_until(&mut session, "turn_canceled").await;
    assert!(interrupt_events.iter().any(|event| matches!(
        event,
        AgentStreamEvent::PermissionResolved {
            resolution: AgentPermissionResponse::Deny { message: Some(message), .. },
            ..
        } if message == "Permission request canceled"
    )));
    let late = session
        .respond_permission(
            &request_id,
            AgentPermissionResponse::Allow {
                selected_action_id: None,
                updated_input: None,
                updated_permissions: None,
            },
        )
        .await
        .expect_err("cancelled permission must not be answerable");
    assert!(matches!(late, ClaudeError::UnknownPermission { .. }));

    let stdin = read_stdin_lines(&temp);
    assert!(
        !stdin.iter().any(|frame| {
            frame["type"] == "control_cancel_request" && frame["request_id"] == "req-perm-0001"
        }),
        "host must not cancel a CLI-originated permission request: {stdin:?}"
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_async_message_returns_wire_cancelled_boolean() {
    let (_temp, mut session) = start_fake("stream").await;
    assert!(
        !session
            .cancel_message("message-to-cancel")
            .await
            .expect("cancel message"),
        "an unknown message uuid is not queued in the CLI"
    );
    session.close().await.expect("close");

    let (_temp, mut session) = start_fake("cancel-false").await;
    assert!(
        !session
            .cancel_message("message-to-cancel")
            .await
            .expect("cancel message")
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn cancel_async_message_requires_boolean_cancelled_field() {
    for script in ["cancel-missing", "cancel-nonbool"] {
        let (_temp, mut session) = start_fake(script).await;
        let error = session
            .cancel_message("message-to-cancel")
            .await
            .expect_err("malformed cancel response must be rejected");
        assert!(
            matches!(
                &error,
                ClaudeError::Control(ClaudeControlError::MalformedResponse { .. })
            ),
            "{error}"
        );
        session.close().await.expect("close");
    }
}

#[tokio::test(flavor = "current_thread")]
async fn session_drop_fails_pending_interrupt_for_cloned_control_client() {
    let (temp, session) = start_fake("interrupt-no-response").await;
    let control = session.control().clone();
    let pending = tokio::spawn(async move { control.interrupt(false).await });
    tokio::time::timeout(
        Duration::from_secs(1),
        wait_for_stdin_containing(&temp, "\"subtype\":\"interrupt\""),
    )
    .await
    .expect("interrupt request did not reach the fake CLI");
    tokio::time::sleep(Duration::from_millis(20)).await;

    drop(session);

    let outcome = tokio::time::timeout(Duration::from_secs(1), pending)
        .await
        .expect("pending interrupt hung after session drop")
        .expect("pending interrupt task");
    let error = outcome.expect_err("the unanswered interrupt must fail at session drop");
    assert!(
        matches!(
            &error,
            ClaudeError::Control(ClaudeControlError::ChannelClosed { reason, .. })
                if reason.contains("dropped")
        ),
        "{error}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn session_drop_closes_stdin_while_control_clone_is_alive() {
    let (temp, session) = start_fake("stdin-eof-watch").await;
    let control = session.control().clone();

    drop(session);

    wait_for_fake_stdin_eof(&temp).await;
    drop(control);
}

#[tokio::test(flavor = "current_thread")]
async fn fresh_session_id_uses_verified_session_id_flag() {
    let temp = tempfile::tempdir().expect("tempdir");
    let record = temp.path().join("record");
    let mut options = ClaudeSessionOptions {
        cwd: temp.path().to_path_buf(),
        session: ClaudeSessionSelection::FreshWithId(SESSION_ID.to_string()),
        ..ClaudeSessionOptions::default()
    };
    options
        .env
        .insert("PASEO_FAKE_CLAUDE_SCRIPT".to_string(), "stream".to_string());
    options.env.insert(
        "PASEO_FAKE_CLAUDE_RECORD_DIR".to_string(),
        record.display().to_string(),
    );
    let spec = ClaudeCliLauncher::new(fake_claude_path())
        .build_spec(&options)
        .expect("spec");
    assert!(
        spec.args
            .iter()
            .any(|arg| *arg == format!("--session-id={SESSION_ID}"))
    );
    let mut session = ClaudeAgentSession::start(spec).await.expect("start");
    session.send_prompt("fresh").await.expect("prompt");
    collect_until(&mut session, "turn_completed").await;
    assert_eq!(session.session_id().as_deref(), Some(SESSION_ID));
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn resume_uses_verified_resume_flag_and_captures_session_id() {
    let temp = tempfile::tempdir().expect("tempdir");
    let record = temp.path().join("record");
    let mut options = ClaudeSessionOptions {
        cwd: temp.path().to_path_buf(),
        session: ClaudeSessionSelection::Resume(SESSION_ID.to_string()),
        ..ClaudeSessionOptions::default()
    };
    options
        .env
        .insert("PASEO_FAKE_CLAUDE_SCRIPT".to_string(), "resume".to_string());
    options.env.insert(
        "PASEO_FAKE_CLAUDE_RECORD_DIR".to_string(),
        record.display().to_string(),
    );
    let spec = ClaudeCliLauncher::new(fake_claude_path())
        .build_spec(&options)
        .expect("spec");
    assert!(
        spec.args
            .iter()
            .any(|arg| *arg == format!("--resume={SESSION_ID}"))
    );
    let mut session = ClaudeAgentSession::start(spec).await.expect("start");
    session.send_prompt("resume").await.expect("prompt");
    let events = collect_until(&mut session, "turn_completed").await;
    assert!(events.iter().any(|event| matches!(event, AgentStreamEvent::ThreadStarted { session_id, .. } if session_id == SESSION_ID)));
    assert_eq!(session.session_id().as_deref(), Some(SESSION_ID));
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn unknown_control_response_id_is_rejected_without_breaking_turn() {
    let (_temp, mut session) = start_fake("unknown-id").await;
    session.send_prompt("hello").await.expect("prompt");
    collect_until(&mut session, "turn_completed").await;
    assert_eq!(session.ignored_unknown_control_responses(), 1);
    session.close().await.expect("close");
}

async fn assert_start_or_stream_failure(spec: paseo_agent::ClaudeCommandSpec) -> String {
    match ClaudeAgentSession::start(spec).await {
        Err(error) => error.to_string(),
        Ok(mut session) => {
            let events = collect_until(&mut session, "turn_failed").await;
            let error = events
                .iter()
                .find_map(|event| match event {
                    AgentStreamEvent::TurnFailed {
                        error, diagnostic, ..
                    } => Some(
                        diagnostic
                            .as_ref()
                            .map(|diagnostic| format!("{error}; {diagnostic}"))
                            .unwrap_or_else(|| error.clone()),
                    ),
                    _ => None,
                })
                .expect("structured turn failure");
            tokio::time::timeout(Duration::from_secs(6), session.close())
                .await
                .expect("close after failure timed out")
                .expect("close after failure");
            error
        }
    }
}

#[tokio::test(flavor = "current_thread")]
async fn initialize_reply_after_exit_is_not_a_successful_start() {
    let (_temp, spec) = fake_spec("descendant-exit");
    let start = tokio::time::timeout(Duration::from_secs(2), ClaudeAgentSession::start(spec))
        .await
        .expect("session start timed out");
    let error = match start {
        Err(error) => error,
        Ok(mut session) => {
            let _ = session.close().await;
            panic!("initialize reply after child exit must not start successfully");
        }
    };
    let text = error.to_string();
    assert!(text.contains("exited"), "{text}");
    assert!(text.contains("code: 7"), "{text}");
}

#[tokio::test(flavor = "current_thread")]
async fn blocked_stdin_write_is_cancelled_and_teardown_finishes() {
    let (_temp, mut spec) = fake_spec("pipe-block-stdin");
    spec.env
        .insert("PASEO_FAKE_CLAUDE_HOLD_MS".to_string(), "5000".to_string());
    let mut session = tokio::time::timeout(Duration::from_secs(2), ClaudeAgentSession::start(spec))
        .await
        .expect("session start timed out")
        .expect("session start");
    let large_prompt = "x".repeat(4 * 1024 * 1024);
    let write = tokio::time::timeout(Duration::from_secs(1), session.send_prompt(large_prompt))
        .await
        .expect("blocked prompt write was not cancelled");
    assert!(
        write.is_err(),
        "the blocked prompt write must finish with an error after stdout EOF"
    );
    tokio::time::timeout(Duration::from_secs(1), session.close())
        .await
        .expect("teardown timed out after blocked stdin write")
        .expect("close after blocked stdin write");
}

#[tokio::test(flavor = "current_thread")]
async fn dropped_large_prompt_write_is_finished_by_transport_without_partial_jsonl() {
    let (temp, mut session) = start_fake("slow-stdin-reader").await;
    let large_prompt = "x".repeat(4 * 1024 * 1024);
    let cancelled =
        tokio::time::timeout(Duration::from_millis(50), session.send_prompt(large_prompt)).await;
    assert!(
        cancelled.is_err(),
        "the large prompt write must still be in flight while the fake CLI is not reading"
    );

    let events = collect_until(&mut session, "turn_completed").await;
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
        "the transport-owned frame must remain valid after the caller is cancelled: {events:?}"
    );
    assert!(
        matches!(session.process_state(), ClaudeProcessState::Ready { .. }),
        "the completed fast turn must not be overwritten back to in_turn: {:?}",
        session.process_state()
    );
    session.close().await.expect("close");

    let stdin = read_stdin_lines(&temp);
    assert_eq!(
        stdin.iter().filter(|frame| frame["type"] == "user").count(),
        1,
        "the cancelled caller must produce exactly one complete user frame: {stdin:?}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn unsupported_control_response_write_does_not_block_disconnect_failure() {
    let (_temp, mut spec) = fake_spec("unsupported-control-block");
    spec.env
        .insert("PASEO_FAKE_CLAUDE_HOLD_MS".to_string(), "5000".to_string());
    let mut session = tokio::time::timeout(Duration::from_secs(2), ClaudeAgentSession::start(spec))
        .await
        .expect("session start timed out")
        .expect("session start");
    let large_prompt = "x".repeat(4 * 1024 * 1024);
    let write = tokio::time::timeout(Duration::from_secs(2), session.send_prompt(large_prompt))
        .await
        .expect("stdin write remained blocked behind the lifecycle actor");
    assert!(
        write.is_err(),
        "the blocked prompt write must settle after stdout EOF is surfaced"
    );
    let events = collect_until(&mut session, "turn_failed").await;
    assert!(
        events
            .iter()
            .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. })),
        "stdout EOF must become a protocol failure even while an unsupported-control response is blocked: {events:?}"
    );
    tokio::time::timeout(Duration::from_secs(1), session.close())
        .await
        .expect("teardown timed out after unsupported-control write block")
        .expect("close after unsupported-control write block");
}

#[tokio::test(flavor = "current_thread")]
async fn malformed_stdout_recovers_and_completes_turn() {
    let (_temp, mut session) = start_fake("malformed").await;
    session.send_prompt("hello").await.unwrap();
    let events = collect_until(&mut session, "turn_completed").await;
    assert!(timeline_texts(&events).contains(&"assistant:Hello".to_owned()));
    assert!(
        !events
            .iter()
            .any(|event| matches!(event, AgentStreamEvent::TurnFailed { .. }))
    );
    session.close().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn sdk_controls_match_live_and_redelivered_envelopes() {
    use serde_json::json;
    let (temp, mut session) = start_fake("sdk-controls").await;
    let expected = [
        json!({"subtype":"success","request_id":"pending","response":{"action":"decline"}}),
        json!({"subtype":"error","request_id":"pending-hook","error":"No hook callback found for ID: old"}),
        json!({"subtype":"success","request_id":"elicitation","response":{"action":"decline"}}),
        json!({"subtype":"error","request_id":"hook_callback","error":"No hook callback found for ID: foo"}),
        json!({"subtype":"error","request_id":"mcp_message","error":"SDK MCP server not found: test"}),
        json!({"subtype":"error","request_id":"oauth_token_refresh","error":"getOAuthToken callback is not provided."}),
        json!({"subtype":"error","request_id":"host_auth_token_refresh","error":"getHostAuthToken callback is not provided."}),
        json!({"subtype":"error","request_id":"remote_control_work_secret","error":"refreshWorkSecret callback is not provided."}),
        json!({"subtype":"error","request_id":"future","error":"Unsupported control request subtype: future","error_code":"unsupported_request"}),
    ];
    for response in &expected {
        let needle = format!(r#""request_id":{}"#, response["request_id"]);
        tokio::time::timeout(
            Duration::from_secs(2),
            wait_for_stdin_containing(&temp, &needle),
        )
        .await
        .expect(&needle);
    }
    session.send_prompt("hello").await.unwrap();
    collect_until(&mut session, "turn_completed").await;
    let replies: Vec<_> = read_stdin_lines(&temp)
        .into_iter()
        .filter(|line| line["type"] == "control_response")
        .collect();
    assert_eq!(replies.len(), expected.len(), "{replies:?}");
    for response in expected {
        assert!(
            replies.contains(&json!({"type":"control_response","response":response})),
            "{replies:?}"
        );
    }
    session.close().await.unwrap();
}

#[tokio::test(flavor = "current_thread")]
async fn early_stdout_eof_is_structured_failure() {
    let (_temp, spec) = fake_spec("early-eof");
    let text = assert_start_or_stream_failure(spec).await;
    assert!(
        text.contains("stdout closed") || text.contains("channel closed"),
        "{text}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn nonzero_exit_is_structured_failure_with_redacted_stderr() {
    let (_temp, spec) = fake_spec("nonzero-exit");
    let text = assert_start_or_stream_failure(spec).await;
    assert!(
        text.contains("channel closed")
            || text.contains("exited")
            || text.contains("stdout closed"),
        "{text}"
    );
    assert!(!text.contains("should-not-leak"), "{text}");
}

#[tokio::test(flavor = "current_thread")]
async fn close_cancels_pending_permission_and_control_state() {
    let (_temp, mut session) = start_fake("permission-allow").await;
    session.send_prompt("run true").await.expect("prompt");
    collect_until(&mut session, "permission_requested").await;
    session.close().await.expect("close");
    let events = collect_until(&mut session, "permission_resolved").await;
    assert!(events.iter().any(|event| matches!(
        event,
        AgentStreamEvent::PermissionResolved {
            resolution: AgentPermissionResponse::Deny { message: Some(message), .. },
            ..
        } if message == "Permission request canceled"
    )));
}

#[tokio::test(flavor = "current_thread")]
async fn cancelled_close_join_keeps_tasks_owned_until_drop_closes_descendant_pipe() {
    let (temp, mut spec) = fake_spec("exit-leaving-stdout-writer");
    let sync_directory = temp.path().join("cancel-sync");
    std::fs::create_dir_all(&sync_directory).expect("cancel synchronization directory");
    spec.env.insert(
        "PASEO_FAKE_CLAUDE_CANCEL_SYNC_DIR".to_string(),
        sync_directory.display().to_string(),
    );
    let mut session = tokio::time::timeout(Duration::from_secs(2), ClaudeAgentSession::start(spec))
        .await
        .expect("session start timed out")
        .expect("session start");
    session.send_prompt("leave a writer").await.expect("prompt");

    let started_marker = sync_directory.join("cancel-descendant-started.txt");
    tokio::time::timeout(Duration::from_secs(1), yield_until_exists(&started_marker))
        .await
        .expect("stdout-writing descendant did not start");
    tokio::time::timeout(Duration::from_secs(1), async {
        while !matches!(
            session.process_state(),
            ClaudeProcessState::Exited { .. } | ClaudeProcessState::ProtocolFailed { .. }
        ) {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("fake CLI did not exit");

    let close = tokio::time::timeout(Duration::from_millis(500), session.close()).await;
    assert!(
        close.is_err(),
        "close must still be joining while the descendant holds stdout open"
    );
    drop(session);
    tokio::time::sleep(Duration::from_millis(20)).await;

    std::fs::write(sync_directory.join("cancel-write-release.txt"), "release")
        .expect("release descendant write");
    let outcome_path = sync_directory.join("cancel-write-result.txt");
    tokio::time::timeout(Duration::from_secs(2), yield_until_exists(&outcome_path))
        .await
        .expect("descendant write outcome timed out");
    let outcome = std::fs::read_to_string(&outcome_path).expect("descendant write outcome");
    assert!(
        outcome.starts_with("error:"),
        "the descendant must observe a closed stdout pipe after session drop: {outcome}"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn close_stdin_allows_clean_exit_and_rejects_late_permission_response() {
    let (_temp, mut session) = start_fake("stream").await;
    session.send_prompt("hello").await.expect("prompt");
    collect_until(&mut session, "turn_completed").await;
    let unknown = session
        .respond_permission(
            "perm-not-present",
            AgentPermissionResponse::Deny {
                selected_action_id: None,
                message: None,
                interrupt: None,
            },
        )
        .await
        .expect_err("unknown permission must be rejected");
    assert!(matches!(unknown, ClaudeError::UnknownPermission { .. }));
    session.close().await.expect("close");
    assert!(matches!(
        session.process_state(),
        ClaudeProcessState::Exited { .. } | ClaudeProcessState::Closing
    ));
}

#[tokio::test(flavor = "current_thread")]
async fn healthy_initialize_reply_after_one_second_uses_configurable_budget() {
    let (_temp, mut spec) = fake_spec("initialize-delayed");
    spec.env.insert(
        "PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS".to_string(),
        "1250".to_string(),
    );
    let mut session = tokio::time::timeout(
        Duration::from_secs(4),
        ClaudeAgentSession::start_with_initialize_timeout(spec, Duration::from_secs(3)),
    )
    .await
    .expect("delayed healthy initialize timed out externally")
    .expect("a healthy initialize reply after one second must be accepted");
    session.close().await.expect("close");
}

#[tokio::test(flavor = "current_thread")]
async fn dropped_first_prompt_then_steer_preserves_submission_order() {
    let (temp, mut session) = start_fake("slow-stdin-reader").await;
    let large_prompt = "x".repeat(4 * 1024 * 1024);
    let first =
        tokio::time::timeout(Duration::from_millis(50), session.send_prompt(large_prompt)).await;
    assert!(
        first.is_err(),
        "the first prompt write must still be in flight before its caller is dropped"
    );
    tokio::time::timeout(Duration::from_secs(4), session.steer("steer after drop"))
        .await
        .expect("steer write timed out")
        .expect("steer write");
    session.close().await.expect("close");

    let stdin = read_stdin_lines(&temp);
    let user_frames = stdin
        .iter()
        .filter(|frame| frame["type"] == "user")
        .collect::<Vec<_>>();
    assert_eq!(user_frames.len(), 2, "recorded stdin frames: {stdin:?}");
    assert_eq!(
        user_frames[0]["message"]["content"][0]["text"]
            .as_str()
            .map(str::len),
        Some(4 * 1024 * 1024),
        "the dropped large prompt must remain first: {user_frames:?}"
    );
    assert_eq!(
        user_frames[1]["message"]["content"][0]["text"].as_str(),
        Some("steer after drop"),
        "the steer must not overtake the first prompt: {user_frames:?}"
    );
    assert_eq!(user_frames[1]["priority"].as_str(), Some("next"));
}

#[tokio::test(flavor = "current_thread")]
async fn untagged_first_result_does_not_settle_queued_steer() {
    let (_temp, mut session) = start_fake("deferred-untagged-result").await;
    session.send_prompt("first").await.expect("first prompt");
    collect_until(&mut session, "turn_started").await;
    session.steer("second").await.expect("steer");
    collect_until(&mut session, "turn_completed").await;
    assert!(
        matches!(session.process_state(), ClaudeProcessState::InTurn { .. }),
        "the untagged first result must leave the queued steer active: {:?}",
        session.process_state()
    );
    collect_until(&mut session, "turn_completed").await;
    assert!(
        matches!(session.process_state(), ClaudeProcessState::Ready { .. }),
        "the tagged second result must settle the queued steer: {:?}",
        session.process_state()
    );
    session.close().await.expect("close");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn interrupt_acknowledgement_follows_active_turn_cleanup() {
    let (_temp, mut session) = start_fake("interrupt").await;
    session.send_prompt("first").await.expect("first prompt");
    collect_until(&mut session, "turn_started").await;
    session.interrupt(false).await.expect("interrupt receipt");
    assert!(
        matches!(session.process_state(), ClaudeProcessState::Ready { .. }),
        "interrupt acknowledgement must not race ahead of turn cleanup: {:?}",
        session.process_state()
    );
    session
        .send_prompt("immediate next")
        .await
        .expect("next prompt after acknowledged interrupt");
    collect_until(&mut session, "turn_completed").await;
    session.close().await.expect("close");
}

fn copy_fake_claude(temp: &TempDir, name: &str) -> PathBuf {
    let copy = temp
        .path()
        .join(format!("{}{}", name, std::env::consts::EXE_SUFFIX));
    std::fs::copy(fake_claude_path(), &copy).expect("copy fake claude");
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut permissions = std::fs::metadata(&copy)
            .expect("copied fake metadata")
            .permissions();
        permissions.set_mode(0o755);
        std::fs::set_permissions(&copy, permissions).expect("copied fake permissions");
    }
    copy
}

#[tokio::test(flavor = "current_thread")]
async fn version_probe_waits_for_delayed_helper_output_within_original_budget() {
    let temp = tempfile::tempdir().expect("tempdir");
    let executable = copy_fake_claude(&temp, "fake-claude-version-helper-delayed");
    let probe = tokio::time::timeout(
        Duration::from_secs(1),
        probe_executable_version(&executable, Duration::from_millis(500)),
    )
    .await
    .expect("version probe exceeded its test deadline")
    .expect("delayed helper version output must be captured");
    assert_eq!(probe.version.as_deref(), Some("2.1.326"));
    assert!(probe.version_output.contains("Claude Code"));
}

#[tokio::test(flavor = "current_thread")]
async fn nonzero_version_probe_with_descendant_held_pipes_preserves_exit_and_stderr() {
    let locator = ClaudeCliLocator::with_executable(fake_claude_path())
        .with_probe_timeout(Duration::from_secs(8));
    let env = std::collections::BTreeMap::from([
        (
            "PASEO_FAKE_CLAUDE_SCRIPT".into(),
            "version-nonzero-descendant-hold".into(),
        ),
        ("PASEO_FAKE_CLAUDE_HOLD_MS".into(), "6000".into()),
    ]);
    let started = std::time::Instant::now();
    let error = tokio::time::timeout(
        Duration::from_secs(15),
        locator.probe_version_with(&[], &env),
    )
    .await
    .expect("version probe exceeded its test deadline")
    .expect_err("nonzero version probe must fail");
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(4),
        "probe took {elapsed:?}, expected bounded drain before descendant EOF at 6s"
    );
    match error {
        ClaudeError::VersionProbeFailed {
            message,
            stderr_tail,
            ..
        } => {
            assert!(message.contains("exited with"), "{message}");
            assert!(message.contains("7"), "{message}");
            assert!(
                stderr_tail.contains("fake version probe failure"),
                "{stderr_tail}"
            );
        }
        other => panic!(
            "descendant-held pipes must not reclassify a known nonzero exit as a timeout: {other}"
        ),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn hung_version_probe_times_out() {
    let locator = ClaudeCliLocator::with_executable(fake_claude_path())
        .with_probe_timeout(Duration::from_secs(1));
    let env = std::collections::BTreeMap::from([
        ("PASEO_FAKE_CLAUDE_SCRIPT".into(), "hold-open".into()),
        ("PASEO_FAKE_CLAUDE_HOLD_MS".into(), "10000".into()),
    ]);
    let error = tokio::time::timeout(
        Duration::from_secs(5),
        locator.probe_version_with(&[], &env),
    )
    .await
    .expect("hung probe exceeded watchdog")
    .expect_err("hung child must time out");
    assert!(matches!(
        error,
        ClaudeError::VersionProbeTimeout {
            timeout_ms: 1000,
            ..
        }
    ));
}

async fn yield_until_exists(path: &std::path::Path) {
    while !path.exists() {
        tokio::task::yield_now().await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn dropped_version_probe_releases_descendant_pipes() {
    let temp = tempfile::tempdir().expect("tempdir");
    let executable = copy_fake_claude(&temp, "fake-claude-version-cancel-descendant");
    let mut probe = Box::pin(probe_executable_version(
        &executable,
        Duration::from_secs(5),
    ));
    let started_marker = executable.with_file_name("cancel-descendant-started.txt");
    let release_marker = executable.with_file_name("cancel-write-release.txt");
    let startup_deadline = tokio::time::sleep(Duration::from_secs(2));
    tokio::pin!(startup_deadline);
    loop {
        tokio::select! {
            biased;
            result = &mut probe => {
                let _ = std::fs::write(&release_marker, "release");
                panic!("probe finished before descendant cancellation setup: {result:?}");
            }
            _ = &mut startup_deadline => {
                let _ = std::fs::write(&release_marker, "release");
                panic!("descendant did not start before the test deadline");
            }
            _ = tokio::task::yield_now() => {
                if started_marker.exists() {
                    break;
                }
            }
        }
    }
    drop(probe);
    std::fs::write(&release_marker, "release").expect("release descendant write");
    let outcome_path = executable.with_file_name("cancel-write-result.txt");
    tokio::time::timeout(Duration::from_secs(2), yield_until_exists(&outcome_path))
        .await
        .expect("descendant write outcome timed out");
    let outcome = std::fs::read_to_string(&outcome_path).expect("descendant write outcome");
    assert!(
        outcome.starts_with("error:"),
        "the descendant must observe a closed pipe after probe cancellation: {outcome}"
    );
}

async fn request_permission(
    session: &mut ClaudeAgentSession,
) -> paseo_protocol::AgentPermissionRequest {
    session.send_prompt("permission").await.expect("prompt");
    collect_until(session, "permission_requested")
        .await
        .into_iter()
        .find_map(|event| match event {
            AgentStreamEvent::PermissionRequested { request, .. } => Some(*request),
            _ => None,
        })
        .expect("permission")
}

#[tokio::test(flavor = "current_thread")]
async fn permission_question_retries_and_filters_rules() {
    use serde_json::json;
    let (temp, mut session) = start_fake("permission-question").await;
    let request = request_permission(&mut session).await;
    let id = &request.id;
    let error = session
        .respond_permission(
            id,
            serde_json::from_value(json!({"behavior":"allow"})).unwrap(),
        )
        .await
        .unwrap_err();
    assert_eq!(
        error,
        ClaudeError::Control(ClaudeControlError::Remote {
            request_id: id.clone(),
            error_code: Some("question_answer_required".into()),
            error: format!(
                "Permission request '{id}' requires updatedInput.answers keyed by a question's full text or header, with a non-empty string value. The request is still pending; retry with that shape."
            ),
        })
    );
    let add = json!({"type":"addRules","rules":[],"behavior":"allow","destination":"session"});
    let remove = json!({"type":"removeRules","rules":[{}],"behavior":"deny","destination":"projectSettings"});
    session.respond_permission(id,serde_json::from_value(json!({
        "behavior":"allow","updatedInput":{"answers":{"Color":" Blue ","unknown":"ignored"},"new":1},
        "updatedPermissions":[add,{"type":"addRules"},{"type":"setMode","rules":[],"behavior":"allow","destination":"session"},remove]
    })).unwrap()).await.unwrap();
    collect_until(&mut session, "turn_completed").await;
    session.close().await.unwrap();
    let responses: Vec<_> = read_stdin_lines(&temp)
        .into_iter()
        .filter(|f| f["response"]["request_id"] == "req-perm-0001")
        .collect();
    assert_eq!(responses.len(), 1);
    assert_eq!(
        responses[0]["response"]["response"],
        json!({
            "behavior":"allow","toolUseID":"toolu_fake000000000000000001",
            "updatedInput":{"context":"original","new":1,"questions":[{"question":"Which color?","header":"Color"}],"answers":{"Which color?":" Blue "}},
            "updatedPermissions":[add,remove]
        })
    );
}

#[tokio::test(flavor = "current_thread")]
async fn permission_plan_switches_before_approval_and_retries_failure() {
    for (script, action, expected) in [
        ("permission-plan", "implement", "acceptEdits"),
        ("permission-plan-retry", "implement", "acceptEdits"),
        ("permission-plan", "implement_resume", "auto"),
        ("permission-plan", "implement_resume", "bypassPermissions"),
    ] {
        let (temp, mut session) = start_fake(script).await;
        if action == "implement_resume" {
            session
                .set_permission_mode(ClaudePermissionMode::parse(expected).unwrap())
                .await
                .unwrap();
            session
                .set_permission_mode(ClaudePermissionMode::Plan)
                .await
                .unwrap();
        }
        let request = request_permission(&mut session).await;
        let actions = request.actions.unwrap();
        assert_eq!(actions[0].id, "reject");
        assert_eq!(actions[1].id, "implement");
        if action == "implement_resume" {
            assert_eq!(
                actions[2].label,
                if expected == "auto" {
                    "Implement with Auto mode"
                } else {
                    "Implement with Bypass"
                }
            );
            assert_eq!(actions[2].id, action);
        } else {
            assert_eq!(actions.len(), 2);
        }
        let response = AgentPermissionResponse::Allow {
            selected_action_id: Some(action.into()),
            updated_input: None,
            updated_permissions: None,
        };
        if script == "permission-plan-retry" {
            assert!(matches!(
                session
                    .respond_permission(&request.id, response.clone())
                    .await,
                Err(ClaudeError::Control(ClaudeControlError::Remote { .. }))
            ));
        }
        session
            .respond_permission(&request.id, response)
            .await
            .unwrap();
        assert_eq!(
            session.current_permission_mode_id().as_deref(),
            Some(expected)
        );
        let events = collect_until(&mut session, "turn_completed").await;
        assert_eq!(
            timeline_texts(&events)
                .iter()
                .filter(|text| *text == "tool:Completed")
                .count(),
            1
        );
        assert!(events.iter().any(|event| {
            let AgentStreamEvent::Timeline { item, .. } = event else {
                return false;
            };
            matches!(
                &**item,
                AgentTimelineItem::ToolCall {
                    call_id,
                    name,
                    detail: ToolCallDetail::Plan { text },
                    metadata: Some(metadata),
                    status: ToolCallStatus::Completed,
                    error: Value::Null,
                    ..
                } if call_id == "toolu_fake000000000000000001"
                    && name == "plan_approval"
                    && text == "Ship"
                    && metadata.len() == 1 && metadata.get("approved") == Some(&Value::Bool(true))
            )
        }));
        session.close().await.unwrap();
        let frames = read_stdin_lines(&temp);
        let index = frames
            .iter()
            .position(|f| f["response"]["request_id"] == "req-perm-0001")
            .unwrap();
        assert_eq!(
            frames[index - 1]["request"]["subtype"],
            "set_permission_mode"
        );
        assert_eq!(frames[index - 1]["request"]["mode"], expected);
        assert_eq!(frames[index]["response"]["response"]["behavior"], "allow");
    }
}

#[tokio::test]
async fn context_usage_and_mode_precede_provider_window_completion() {
    let (_temp, mut session) = start_fake("context-usage").await;
    session.send_prompt("usage").await.expect("prompt");
    let events = collect_until(&mut session, "turn_completed").await;
    let updates: Vec<_> = events
        .iter()
        .filter_map(|event| match event {
            AgentStreamEvent::UsageUpdated { usage, .. } => usage.context_window_used_tokens,
            _ => None,
        })
        .collect();
    assert_eq!(updates, [15., 19., 7.]);
    assert_eq!(events.iter().filter(|event| matches!(event, AgentStreamEvent::ModeChanged {current_mode_id:Some(id),..} if id=="plan")).count(),1);
    assert_eq!(
        session.current_permission_mode_id().as_deref(),
        Some("plan")
    );
    assert!(
        matches!(events.last(), Some(AgentStreamEvent::TurnCompleted { usage:Some(u),.. }) if u.context_window_max_tokens==Some(1000000.))
    );
}

async fn rewind_session(behavior: &str) -> (TempDir, ClaudeAgentSession) {
    let (temp, mut spec) = fake_spec("rewind");
    spec.env.insert(
        "CLAUDE_CONFIG_DIR".into(),
        temp.path().join("config").display().to_string(),
    );
    spec.env
        .insert("PASEO_FAKE_CLAUDE_REWIND_FILES".into(), behavior.into());
    spec.args.push(format!("--session-id={SESSION_ID}"));
    (temp, ClaudeAgentSession::start(spec).await.unwrap())
}

async fn rewind_turn(session: &mut ClaudeAgentSession, prompt: &str, prior: usize) -> String {
    let id = session.send_prompt(prompt).await.unwrap();
    let events = collect_until(session, "turn_completed").await;
    assert_eq!(
        timeline_texts(&events),
        [format!("assistant:prior turns: {prior}")]
    );
    id
}

#[tokio::test]
async fn rewind_resumes_only_the_retained_history_then_can_start_fresh() {
    use paseo_agent::{AgentRewindMode::Conversation, ClaudeRewindCut, ClaudeRewindOutcome};

    let (temp, mut session) = rewind_session("").await;
    let one = rewind_turn(&mut session, "one", 0).await;
    let two = rewind_turn(&mut session, "two", 1).await;
    let three = rewind_turn(&mut session, "three", 2).await;
    let dir = paseo_agent::claude_project_dir(&temp.path().join("config"), temp.path());
    let source = dir.join(format!("{SESSION_ID}.jsonl"));
    let data = std::fs::read_to_string(&source).unwrap();
    let users: Vec<_> = data
        .lines()
        .step_by(2)
        .map(|line| serde_json::from_str::<Value>(line).unwrap()["uuid"].clone())
        .collect();
    assert_eq!(users, [one.clone(), two.clone(), three]);
    assert!(matches!(
        session.rewind("missing", Conversation).await,
        ClaudeRewindOutcome::NotApplied(_)
    ));
    assert_eq!(session.session_id().unwrap(), SESSION_ID);
    let outcome = session.rewind(&two, Conversation).await;
    let ClaudeRewindOutcome::Applied {
        cut: ClaudeRewindCut::AtTarget,
        new_session_id,
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_ne!(new_session_id, SESSION_ID);
    assert_eq!(session.session_id().unwrap(), new_session_id);
    assert!(session.try_next_event().is_none());
    assert!(
        tokio::time::timeout(Duration::from_millis(20), session.next_event())
            .await
            .is_err()
    );
    let argv = || {
        serde_json::from_slice::<Vec<String>>(
            &std::fs::read(temp.path().join("record/argv.json")).unwrap(),
        )
        .unwrap()
    };
    assert!(argv().contains(&format!("--session-id={SESSION_ID}")));
    rewind_turn(&mut session, "replacement", 1).await;
    assert_eq!(session.session_id().unwrap(), new_session_id);
    assert!(argv().contains(&format!("--resume={new_session_id}")));
    assert!(!argv().iter().any(|a| a.starts_with("--session-id")));
    assert_eq!(std::fs::read_to_string(&source).unwrap(), data);

    // Retained prompts keep their original daemon identity across SDK UUID rewrites.
    assert_eq!(
        session
            .rewind(&one, paseo_agent::AgentRewindMode::Files)
            .await,
        ClaudeRewindOutcome::Applied {
            cut: ClaudeRewindCut::AtTarget,
            new_session_id: new_session_id.clone(),
        }
    );
    let outcome = session.rewind(&one, Conversation).await;
    let ClaudeRewindOutcome::Applied {
        cut: ClaudeRewindCut::After {
            retained_message_id: None,
        },
        new_session_id: fresh,
    } = outcome
    else {
        panic!("{outcome:?}");
    };
    assert_ne!(fresh, new_session_id);
    rewind_turn(&mut session, "new start", 0).await;
    assert!(argv().contains(&format!("--session-id={fresh}")));
    assert!(!argv().iter().any(|a| a.starts_with("--resume")));
    assert_eq!(session.session_id().unwrap(), fresh);
    session.close().await.unwrap();
}

#[tokio::test]
async fn rewind_files_keeps_history_and_both_requires_checkpoint_acknowledgement() {
    use paseo_agent::{
        AgentRewindMode::{Both, Files},
        ClaudeRewindCut,
        ClaudeRewindOutcome::*,
    };

    let (_temp, mut session) = rewind_session("").await;
    let one = rewind_turn(&mut session, "one", 0).await;
    assert_eq!(
        session.rewind(&one, Files).await,
        Applied {
            cut: ClaudeRewindCut::AtTarget,
            new_session_id: SESSION_ID.into(),
        }
    );
    let two = rewind_turn(&mut session, "two", 1).await;
    assert!(matches!(
        session.rewind(&two, Both).await,
        Applied {
            cut: ClaudeRewindCut::AtTarget,
            ..
        }
    ));
    rewind_turn(&mut session, "replacement", 1).await;
    session.close().await.unwrap();

    for behavior in ["reject", "malformed"] {
        let (_temp, mut session) = rewind_session(behavior).await;
        rewind_turn(&mut session, "one", 0).await;
        let two = rewind_turn(&mut session, "two", 1).await;
        let outcome = session.rewind(&two, Both).await;
        match behavior {
            "reject" => assert!(matches!(outcome, NotApplied(_)), "{outcome:?}"),
            _ => assert!(matches!(outcome, Unknown(_)), "{outcome:?}"),
        }
        assert_eq!(session.session_id().unwrap(), SESSION_ID);
        rewind_turn(&mut session, "still here", 2).await;
        session.close().await.unwrap();
    }
}

mod rewind_plan {
    use super::*;
    use paseo_agent::{AgentRewindMode, ClaudeRewindOutcome};

    #[tokio::test]
    async fn retains_auto_action_after_relaunch() {
        let (temp, mut spec) = fake_spec("rewind");
        spec.env.insert(
            "CLAUDE_CONFIG_DIR".into(),
            temp.path().join("config").display().to_string(),
        );
        let mut original = ClaudeAgentSession::start(spec.clone()).await.unwrap();
        rewind_turn(&mut original, "one", 0).await;
        let target = rewind_turn(&mut original, "two", 1).await;
        let id = original.session_id().unwrap();
        original.close().await.unwrap();

        // Use the recorded transcript with a fake that requests plan approval.
        spec.args.extend(["--resume".to_string(), id]);
        spec.env
            .insert("PASEO_FAKE_CLAUDE_SCRIPT".into(), "permission-plan".into());
        let mut session = ClaudeAgentSession::start(spec).await.unwrap();
        for mode in [ClaudePermissionMode::Auto, ClaudePermissionMode::Plan] {
            session.set_permission_mode(mode).await.unwrap();
        }
        assert!(matches!(
            session.rewind(&target, AgentRewindMode::Conversation).await,
            ClaudeRewindOutcome::Applied { .. }
        ));
        let actions = request_permission(&mut session).await.actions.unwrap();
        assert!(actions.iter().any(|action| {
            action.id == "implement_resume" && action.label == "Implement with Auto mode"
        }));
        session.close().await.unwrap();
    }
}

#[tokio::test]
async fn rewind_before_first_prompt_on_an_imported_session() {
    use paseo_agent::{AgentRewindMode, ClaudeRewindCut, ClaudeRewindOutcome};

    let (temp, mut spec) = fake_spec("rewind");
    let root = temp.path().join("config");
    spec.env
        .insert("CLAUDE_CONFIG_DIR".into(), root.display().to_string());
    let mut original = ClaudeAgentSession::start(spec.clone()).await.unwrap();
    rewind_turn(&mut original, "one", 0).await;
    let two = rewind_turn(&mut original, "two", 1).await;
    let id = original.session_id().unwrap();
    original.close().await.unwrap();

    spec.args.extend(["--resume".to_string(), id.clone()]);
    let mut resumed = ClaudeAgentSession::start(spec).await.unwrap();
    assert_eq!(resumed.session_id().unwrap(), id);
    resumed
        .set_permission_mode(ClaudePermissionMode::Plan)
        .await
        .unwrap();
    resumed.set_model(Some("claude-opus-4-6")).await.unwrap();
    let outcome = resumed.rewind(&two, AgentRewindMode::Conversation).await;
    assert!(
        matches!(
            outcome,
            ClaudeRewindOutcome::Applied {
                cut: ClaudeRewindCut::AtTarget,
                ..
            }
        ),
        "{outcome:?}"
    );
    rewind_turn(&mut resumed, "replacement", 1).await;
    let args: Vec<String> =
        serde_json::from_slice(&std::fs::read(temp.path().join("record/argv.json")).unwrap())
            .unwrap();
    assert!(!args.contains(&id));
    assert!(args.contains(&"--model=claude-opus-4-6".to_string()));
    assert!(args.contains(&"--permission-mode=plan".to_string()));
    resumed.close().await.unwrap();
}
