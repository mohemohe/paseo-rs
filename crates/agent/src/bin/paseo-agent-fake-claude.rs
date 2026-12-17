#![forbid(unsafe_code)]

use serde_json::{Value, json};
use std::cell::RefCell;
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::env;
use std::fs::{self, File, OpenOptions};
use std::io::{self, BufRead, BufReader, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::Duration;
use uuid::Uuid;

const SESSION_ID: &str = "11111111-1111-4111-8111-111111111111";
const MODEL: &str = "claude-sonnet-4-5";
const PERMISSION_MODES: [&str; 7] = [
    "acceptEdits",
    "auto",
    "bypassPermissions",
    "default",
    "dontAsk",
    "manual",
    "plan",
];
const EFFORT_LEVELS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];
const IMAGE_MEDIA_TYPES: [&str; 4] = ["image/jpeg", "image/png", "image/gif", "image/webp"];

/// Session configuration the fake reports in `system/init` and changes through
/// `set_model`, `set_permission_mode` and `apply_flag_settings`.
struct SessionConfig {
    mcp_servers: BTreeMap<String, Vec<String>>,
    partial_messages: bool,
    model: String,
    permission_mode: String,
    allow_bypass: bool,
    flag_settings: serde_json::Map<String, Value>,
}

static SESSION_CONFIG: Mutex<Option<SessionConfig>> = Mutex::new(None);

fn with_session_config<T>(apply: impl FnOnce(&mut SessionConfig) -> T) -> T {
    let mut guard = SESSION_CONFIG
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let config = guard.get_or_insert_with(|| SessionConfig {
        mcp_servers: BTreeMap::new(),
        partial_messages: false,
        model: MODEL.to_string(),
        permission_mode: "default".to_string(),
        allow_bypass: false,
        flag_settings: serde_json::Map::new(),
    });
    apply(config)
}

fn session_model() -> String {
    with_session_config(|config| config.model.clone())
}

thread_local! {
    // User messages read from stdin that the fake has not started yet, in arrival order.
    static UNSTARTED_USER_MESSAGES: RefCell<VecDeque<String>> = const { RefCell::new(VecDeque::new()) };
}

fn queue_user_message(user_uuid: &str) {
    UNSTARTED_USER_MESSAGES.with(|queue| {
        queue.borrow_mut().push_back(user_uuid.to_string());
    });
}

fn start_user_message(user_uuid: &str) {
    UNSTARTED_USER_MESSAGES.with(|queue| {
        let mut queue = queue.borrow_mut();
        if let Some(position) = queue.iter().position(|queued| queued == user_uuid) {
            queue.remove(position);
        }
    });
}

fn user_message_is_queued(user_uuid: &str) -> bool {
    UNSTARTED_USER_MESSAGES.with(|queue| queue.borrow().iter().any(|queued| queued == user_uuid))
}

fn withdraw_user_message(user_uuid: &str) -> bool {
    UNSTARTED_USER_MESSAGES.with(|queue| {
        let mut queue = queue.borrow_mut();
        if let Some(position) = queue.iter().position(|queued| queued == user_uuid) {
            queue.remove(position);
            true
        } else {
            false
        }
    })
}

fn main() {
    if let Err(error) = run() {
        eprintln!("fake claude error: {error}");
        std::process::exit(2);
    }
}

fn run() -> Result<(), String> {
    let args = env::args().skip(1).collect::<Vec<_>>();
    // Naming and discovery share the interactive agent's environment.
    let internal = args.iter().any(|arg| arg == "--no-session-persistence");
    let record_dir = env::var_os("PASEO_FAKE_CLAUDE_RECORD_DIR").map(|root| {
        let root = PathBuf::from(root);
        if internal {
            root.join("internal")
        } else {
            root
        }
    });
    let initial_script = env::var("PASEO_FAKE_CLAUDE_SCRIPT").unwrap_or_default();
    if initial_script == "hold-open" {
        std::thread::sleep(Duration::from_millis(hold_open_ms()));
        return Ok(());
    }
    if initial_script == "descendant-initialize" {
        let initialize_id = env::var("PASEO_FAKE_CLAUDE_INITIALIZE_ID")
            .unwrap_or_else(|_| "req-init-0001".to_string());
        std::thread::sleep(Duration::from_millis(50));
        emit(initialize_response(&initialize_id), false)?;
        std::thread::sleep(Duration::from_millis(100));
        return Ok(());
    }
    if initial_script == "version-delayed-writer" {
        std::thread::sleep(Duration::from_millis(80));
        println!("2.1.326 (Claude Code)");
        return Ok(());
    }
    if initial_script == "version-cancel-writer" {
        let sync_directory = env::var_os("PASEO_FAKE_CLAUDE_CANCEL_SYNC_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                env::current_exe()
                    .ok()
                    .and_then(|path| path.parent().map(|parent| parent.to_path_buf()))
            })
            .ok_or_else(|| "missing cancel synchronization directory".to_string())?;
        let release_marker = sync_directory.join("cancel-write-release.txt");
        let output = {
            let mut stdout = io::stdout().lock();
            write_file_atomically(
                &sync_directory.join("cancel-descendant-started.txt"),
                "started",
            )?;
            while !release_marker.exists() {
                std::thread::yield_now();
            }
            let chunk = [b'v'; 8192];
            loop {
                if let Err(error) = stdout.write_all(&chunk).and_then(|()| stdout.flush()) {
                    break format!("error:{error}");
                }
            }
        };
        write_file_atomically(&sync_directory.join("cancel-write-result.txt"), &output)?;
        return Ok(());
    }
    if initial_script == "stdin-eof-helper" {
        let record_dir =
            record_dir.ok_or_else(|| "missing stdin EOF record directory".to_string())?;
        let mut input = io::stdin().lock();
        let mut discarded = Vec::new();
        input
            .read_to_end(&mut discarded)
            .map_err(|error| error.to_string())?;
        write_file_atomically(&record_dir.join("stdin-eof.txt"), "eof")?;
        return Ok(());
    }
    if args.iter().any(|arg| arg == "--version") {
        if let Some(directory) = record_dir {
            fs::create_dir_all(&directory).map_err(|e| e.to_string())?;
            let mut log = OpenOptions::new()
                .create(true)
                .append(true)
                .open(directory.join("versions.log"))
                .map_err(|e| e.to_string())?;
            writeln!(log, "{}", std::process::id()).map_err(|e| e.to_string())?;
        }
        let executable_name = env::current_exe()
            .ok()
            .and_then(|path| {
                path.file_name()
                    .map(|name| name.to_string_lossy().into_owned())
            })
            .unwrap_or_default();
        if initial_script == "version-helper-delayed"
            || executable_name.contains("version-helper-delayed")
        {
            spawn_version_writer_descendant("version-delayed-writer")?;
        } else if initial_script == "version-cancel-descendant"
            || executable_name.contains("version-cancel-descendant")
        {
            spawn_version_writer_descendant("version-cancel-writer")?;
        } else if initial_script == "version-nonzero-descendant-hold"
            || executable_name.contains("version-nonzero-descendant-hold")
        {
            eprintln!("fake version probe failure");
            spawn_stdio_holding_descendant()?;
            std::process::exit(7);
        } else {
            println!("2.1.326 (Claude Code)");
            if initial_script == "version-descendant-hold"
                || executable_name.contains("version-descendant-hold")
            {
                spawn_stdio_holding_descendant()?;
            }
        }
        return Ok(());
    }
    // The command replacement test simulates a wrapper consuming this one argument.
    let upstream_discovery = match args.as_slice() {
        [marker, rest @ ..] if marker == "--fake-wrapper" => validate_streaming_args(rest)?,
        _ => validate_streaming_args(&args)?,
    };
    let launch_settings = launch_flag_settings(&args)?;
    with_session_config(|config| {
        if let Some(model) = flag_value(&args, "--model") {
            config.model = model;
        }
        if let Some(mode) = flag_value(&args, "--permission-mode") {
            config.permission_mode = mode;
        }
        config.allow_bypass = args
            .iter()
            .any(|arg| arg == "--allow-dangerously-skip-permissions");
        config.partial_messages = args.iter().any(|arg| arg == "--include-partial-messages")
            && env::var("PASEO_FAKE_CLAUDE_PARTIAL").as_deref() != Ok("0");
        config.flag_settings = launch_settings;
    });

    let script = env::var("PASEO_FAKE_CLAUDE_SCRIPT").unwrap_or_else(|_| "stream".to_string());
    let metadata_stream = internal && matches!(script.as_str(), "stream" | "interrupt" | "mcp");
    let mut transcript = (script == "rewind")
        .then(|| RewindTranscript::open(&args))
        .transpose()?;
    let preinit_script = script == "interrupt-rate-limit-queue-started-preinit";
    if let Some(directory) = &record_dir {
        fs::create_dir_all(directory).map_err(|error| error.to_string())?;
        if internal {
            let mut log = OpenOptions::new()
                .create(true)
                .append(true)
                .open(directory.join("discoveries.log"))
                .map_err(|e| e.to_string())?;
            writeln!(log, "{}", std::process::id()).map_err(|e| e.to_string())?;
        }
    }
    // Keep the upstream discovery probe from overwriting other internal records.
    let record_dir = record_dir.filter(|_| !upstream_discovery);
    if let Some(directory) = &record_dir {
        write_json(
            &directory.join("argv.json"),
            &Value::Array(args.iter().map(|arg| Value::String(arg.clone())).collect()),
        )?;
        fs::write(
            directory.join("cwd.txt"),
            env::current_dir()
                .map_err(|error| error.to_string())?
                .display()
                .to_string(),
        )
        .map_err(|error| error.to_string())?;
        write_json(&directory.join("env.json"), &recorded_env())?;
        let log = directory.join("stdin.jsonl");
        if matches!(script.as_str(), "interrupt" | "interrupt-exit") && log.exists() {
            // Preserve earlier launches while keeping stdin.jsonl specific to this launch.
            let mut launch = 1;
            while directory.join(format!("stdin-{launch}.jsonl")).exists() {
                launch += 1;
            }
            fs::rename(&log, directory.join(format!("stdin-{launch}.jsonl")))
                .map_err(|error| error.to_string())?;
        }
        File::create(log).map_err(|error| error.to_string())?;
    }

    let resume = flag_value(&args, "--resume");
    let exit_after_interrupt = script == "interrupt-exit" && resume.is_none();
    let script = match script.as_str() {
        "interrupt-exit" if exit_after_interrupt => "interrupt".to_string(),
        "resume-startup-error" if resume.is_some() => std::process::exit(7),
        "interrupt-exit" | "resume-startup-error" => "stream".to_string(),
        "missing-resume-mismatch" if resume.is_none() => "stream".to_string(),
        _ => script,
    };

    let stdin = io::stdin();
    let mut input = BufReader::new(stdin.lock());
    let first_line = next_line(&mut input)?;
    record_stdin(record_dir.as_deref(), &first_line)?;
    let first: Value = serde_json::from_str(&first_line)
        .map_err(|error| format!("invalid initialize JSON: {error}"))?;
    let initialize_id = first
        .get("request_id")
        .and_then(Value::as_str)
        .filter(|_| first.get("type").and_then(Value::as_str) == Some("control_request"))
        .filter(|_| {
            first
                .get("request")
                .and_then(|request| request.get("subtype"))
                .and_then(Value::as_str)
                == Some("initialize")
        })
        .ok_or_else(|| "first stdin frame was not an initialize control request".to_string())?;
    if script == "subagents" {
        for flag in ["forwardSubagentText", "perTaskStopAffordance"] {
            if first["request"][flag] != true {
                return Err(format!("missing initialize flag {flag}"));
            }
        }
    }
    if script == "initialize-silent" {
        std::thread::sleep(Duration::from_millis(hold_open_ms()));
        return Ok(());
    }
    if script == "initialize-delayed" {
        let delay = env::var("PASEO_FAKE_CLAUDE_INITIALIZE_DELAY_MS")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(1250);
        std::thread::sleep(Duration::from_millis(delay));
    }
    let mut initialize_response = initialize_response(initialize_id);
    if first["request"]["mcpServers"].is_object() || first["request"]["sdkMcpServers"].is_array() {
        initialize_response["response"]["response"]["mcp_servers_applied"] = json!(true);
    }
    if script == "slash-commands" {
        initialize_response["response"]["response"]["commands"] = json!([
            {"name":"review","description":"Review changes","argumentHint":"[path]"}
        ]);
    }
    if env::var("PASEO_FAKE_CLAUDE_MYTHOS").as_deref() == Ok("1") {
        initialize_response["response"]["response"]["models"] = json!([
            {"value":"mythos","resolvedModel":"claude-mythos-5-2","displayName":"Mythos 5.2","description":"Requires verified access"},
            {"value":"claude-sonnet-4-6","displayName":"Sonnet 4.6","description":"Sonnet"},
            {"value":"unknown","displayName":"Unknown","description":"Unknown"}
        ]);
    }
    if script == "descendant-exit" {
        let executable = env::current_exe().map_err(|error| error.to_string())?;
        Command::new(executable)
            .env("PASEO_FAKE_CLAUDE_SCRIPT", "descendant-initialize")
            .env("PASEO_FAKE_CLAUDE_INITIALIZE_ID", initialize_id)
            .stdin(Stdio::null())
            .stdout(Stdio::inherit())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| error.to_string())?;
        std::process::exit(7);
    }
    if script == "initialize-error" {
        emit(
            json!({
                "type":"control_response",
                "response":{"subtype":"error","request_id":initialize_id,"error":"initialize rejected","error_code":"fake_initialize_error"}
            }),
            false,
        )?;
    } else {
        if script == "pending-permission" {
            initialize_response["response"]["pending_permission_requests"] = json!([{
                "type":"control_request",
                "request_id":"req-perm-0001",
                "request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"true"},"tool_use_id":"toolu_fake000000000000000001"}
            }]);
        }
        if script == "pending-permission-duplicate" {
            initialize_response["response"]["pending_permission_requests"] = json!([
                {
                    "type":"control_request",
                    "request_id":"req-perm-0001",
                    "request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"true"},"tool_use_id":"toolu_fake000000000000000001"}
                },
                {
                    "type":"control_request",
                    "request_id":"req-perm-0001",
                    "request":{"subtype":"can_use_tool","tool_name":"Bash","input":{"command":"true"},"tool_use_id":"toolu_fake000000000000000001"}
                }
            ]);
        }
        if script == "stdin-eof-watch" {
            spawn_stdin_eof_helper()?;
        }
        if script == "sdk-controls" {
            initialize_response["response"]["pending_elicitation_requests"] = json!([
                {"type":"control_request","request_id":"pending","request":{"subtype":"elicitation"}}
            ]);
            initialize_response["response"]["pending_user_dialog_requests"] = json!([
                {"type":"control_request","request_id":"pending-dialog","request":{"subtype":"request_user_dialog"}}
            ]);
            initialize_response["response"]["pending_permission_requests"] = json!([
                {"type":"control_request","request_id":"pending-hook","request":{"subtype":"hook_callback","callback_id":"old"}}
            ]);
        }
        emit(initialize_response, false)?;
    }

    match script.as_str() {
        "early-eof" => return Ok(()),
        "sdk-controls" => {
            for request in [
                json!({"subtype":"request_user_dialog"}),
                json!({"subtype":"hook_callback","callback_id":"foo"}),
                json!({"subtype":"mcp_message","server_name":"test"}),
                json!({"subtype":"elicitation"}),
                json!({"subtype":"oauth_token_refresh"}),
                json!({"subtype":"host_auth_token_refresh"}),
                json!({"subtype":"remote_control_work_secret"}),
                json!({"subtype":"future"}),
            ] {
                emit(
                    json!({"type":"control_request","request_id":request["subtype"],"request":request}),
                    false,
                )?;
            }
        }
        "nonzero-exit" => {
            eprintln!("fatal fake failure token=should-not-leak");
            std::process::exit(7);
        }
        _ => {}
    }

    if script == "slow-stdin-reader" {
        std::thread::sleep(Duration::from_millis(400));
    }

    if script == "unknown-id" {
        emit(
            json!({"type":"control_response","response":{"subtype":"success","request_id":"req-unknown","response":{}}}),
            false,
        )?;
    }

    if script == "pipe-block-stdin" {
        let mut byte = [0_u8; 1];
        input
            .read_exact(&mut byte)
            .map_err(|error| error.to_string())?;
        spawn_stdin_holding_descendant()?;
        std::process::exit(0);
    }

    if script == "unsupported-control-block" {
        let mut byte = [0_u8; 1];
        input
            .read_exact(&mut byte)
            .map_err(|error| error.to_string())?;
        emit(
            json!({
                "type":"control_request","request_id":"req-unsupported-0001","request":{"subtype":"unsupported_probe"}
            }),
            false,
        )?;
        spawn_stdin_holding_descendant()?;
        std::process::exit(0);
    }

    let missing_resume = if matches!(
        script.as_str(),
        "missing-resume" | "missing-resume-mismatch"
    ) {
        resume
    } else {
        None
    };
    let mut interrupted_once = false;
    let mut interrupted_twice = false;
    let mut user_turn_sequence = 0_u64;
    let mut current_user_uuid: Option<String> = None;
    let mut first_user_uuid: Option<String> = None;
    let mut queued_user_uuid: Option<String> = None;
    let mut replacement_user_uuid: Option<String> = None;
    let mut deferred_first_user_uuid: Option<String> = None;
    let mut user_turn_sequences: BTreeMap<String, u64> = BTreeMap::new();
    let mut active_preinit_user_uuid: Option<String> = None;
    let mut queued_preinit_user_uuids: VecDeque<String> = VecDeque::new();
    let mut preinit_stream_event_emissions = 0_u64;
    let mut mcp = (script == "mcp")
        .then(|| FakeMcp::start(&first["request"]))
        .transpose()?;
    let mut held = VecDeque::new();
    loop {
        let busy = mcp.as_ref().is_some_and(|state| state.pending.is_some());
        let frame: Value = if !busy && let Some(frame) = held.pop_front() {
            frame
        } else {
            let Some(line) = next_line_optional(&mut input)? else {
                break;
            };
            record_stdin(record_dir.as_deref(), &line)?;
            let Ok(frame) = serde_json::from_str::<Value>(&line) else {
                continue;
            };
            if busy && frame["type"] == "user" {
                held.push_back(frame);
                continue;
            }
            frame
        };
        match frame.get("type").and_then(Value::as_str) {
            Some("user") => {
                if upstream_discovery {
                    return Err("discovery accepts initialize only".into());
                }
                validate_user_content(&frame)?;
                let user_uuid = frame
                    .get("uuid")
                    .and_then(Value::as_str)
                    .unwrap_or("user-unknown");
                if metadata_stream && is_workspace_prompt(&frame["message"]["content"]) {
                    emit_system_init(user_uuid, true)?;
                    if let Some(ms) = env::var("PASEO_FAKE_CLAUDE_NAMING_DELAY_MS")
                        .ok()
                        .and_then(|value| value.parse().ok())
                    {
                        std::thread::sleep(Duration::from_millis(ms));
                    }
                    let text = env::var("PASEO_FAKE_CLAUDE_NAMING_REPLY").unwrap_or_else(|_| {
                        r#"{"title":"Test workspace","branch":"test-workspace"}"#.into()
                    });
                    emit(
                        json!({
                            "type":"assistant","uuid":"assistant-workspace","session_id":SESSION_ID,
                            "user_message_uuid":user_uuid,"parent_tool_use_id":null,
                            "message":{"id":"msg-workspace","role":"assistant","model":session_model(),
                                "content":[{"type":"text","text":text}],"stop_reason":"end_turn"}
                        }),
                        false,
                    )?;
                    emit_result(user_uuid, true, false)?;
                    continue;
                }
                if let Some(transcript) = &mut transcript {
                    transcript.turn(user_uuid, &frame["message"])?;
                    continue;
                }
                user_turn_sequence += 1;
                if user_turn_sequence == 1
                    && let Some(id) = missing_resume.as_deref()
                {
                    let reported_id = if script == "missing-resume-mismatch" {
                        "22222222-2222-4222-8222-222222222222"
                    } else {
                        id
                    };
                    emit(
                        json!({
                            "type":"result", "subtype":"error_during_execution", "is_error":true,
                            "errors":[format!("No conversation found with session ID: {reported_id}")],
                            "duration_ms":1, "duration_api_ms":1, "num_turns":1, "total_cost_usd":0.0,
                            "usage":{"input_tokens":1,"output_tokens":0}, "uuid":"result-missing",
                            "session_id":id, "user_message_uuid":user_uuid
                        }),
                        false,
                    )?;
                    continue;
                }
                let turn_sequence = user_turn_sequence;
                queue_user_message(user_uuid);
                current_user_uuid = Some(user_uuid.to_string());
                if first_user_uuid.is_none() {
                    first_user_uuid = Some(user_uuid.to_string());
                } else if queued_user_uuid.is_none()
                    && first_user_uuid.as_deref() != Some(user_uuid)
                {
                    queued_user_uuid = Some(user_uuid.to_string());
                }
                user_turn_sequences
                    .entry(user_uuid.to_string())
                    .or_insert(turn_sequence);
                if preinit_script {
                    if active_preinit_user_uuid.is_none() {
                        active_preinit_user_uuid = Some(user_uuid.to_string());
                    } else if active_preinit_user_uuid.as_deref() != Some(user_uuid) {
                        queued_preinit_user_uuids.push_back(user_uuid.to_string());
                    }
                }
                match script.as_str() {
                    "mcp" => mcp.as_mut().unwrap().turn(
                        &frame["message"]["content"],
                        user_uuid,
                        turn_sequence,
                    )?,
                    "subagents" => emit_subagent_turn(user_uuid)?,
                    "rate-limit-observation" => {
                        emit_stream_reply(user_uuid, false, turn_sequence)?;
                        emit(
                            json!({
                                "type":"rate_limit_event",
                                "rate_limit_info":{"unifiedWindows":{"five_hour":{
                                    "utilization":0.4321,"resetsAt":1800000000
                                }}}
                            }),
                            false,
                        )?;
                        emit_result(user_uuid, true, false)?;
                    }
                    "context-usage" => {
                        emit_system_init(user_uuid, true)?;
                        let usage = json!({"input_tokens":10,"cache_creation_input_tokens":2,"cache_read_input_tokens":3,"output_tokens":4});
                        emit_many_one_write(&[
                            json!({"type":"stream_event","uuid":stream_event_uuid(turn_sequence,1),"session_id":SESSION_ID,"event":{"type":"message_start","message":{"id":"msg","model":"test-model","usage":{"input_tokens":10,"cache_creation_input_tokens":2,"cache_read_input_tokens":3}}}}),
                            json!({"type":"stream_event","uuid":stream_event_uuid(turn_sequence,2),"session_id":SESSION_ID,"event":{"type":"message_delta","usage":{"output_tokens":4}}}),
                            json!({"type":"assistant","uuid":"snapshot","session_id":SESSION_ID,"message":{"id":"msg","model":"test-model","content":[],"usage":usage}}),
                            json!({"type":"system","subtype":"status","permissionMode":"plan"}),
                            json!({"type":"system","subtype":"compact_boundary","compact_metadata":{"post_tokens":7}}),
                            json!({"type":"result","subtype":"success","uuid":"result","session_id":SESSION_ID,"user_message_uuid":user_uuid,"is_error":false,"usage":usage,"modelUsage":{"test-model":{"contextWindow":1000000}}}),
                        ])?;
                    }
                    "non-utf8-final-result" => {
                        let assistant = json!({
                            "type":"assistant", "uuid":"assistant-final", "session_id":SESSION_ID,
                            "user_message_uuid":user_uuid, "parent_tool_use_id":null,
                            "message":{"id":"msg-final","role":"assistant","model":"claude-sonnet-4-5",
                                "content":[{"type":"text","text":"Hello world"}],"stop_reason":"end_turn"}
                        });
                        let result = json!({
                            "type":"result", "subtype":"success", "is_error":false,
                            "result":"done", "uuid":"result-final", "session_id":SESSION_ID,
                            "user_message_uuid":user_uuid
                        });
                        let mut stdout = io::stdout().lock();
                        stdout.write_all(b"\xff\n").map_err(|e| e.to_string())?;
                        write!(stdout, "{assistant}\n{result}").map_err(|e| e.to_string())?;
                        return stdout.flush().map_err(|e| e.to_string());
                    }
                    "deferred-untagged-result" => {
                        if deferred_first_user_uuid.is_none() {
                            emit_system_init(user_uuid, true)?;
                            deferred_first_user_uuid = Some(user_uuid.to_string());
                        } else {
                            emit_untagged_result()?;
                            std::thread::sleep(Duration::from_millis(300));
                            emit_result(user_uuid, true, false)?;
                        }
                    }
                    "interrupt-rate-limit-queue-started-preinit" => {
                        if active_preinit_user_uuid.as_deref() == Some(user_uuid) {
                            emit_system_init(user_uuid, true)?;
                        }
                    }
                    "interrupt-late-queued-starts" => {
                        if !interrupted_once {
                            emit_system_init(user_uuid, true)?;
                        } else if interrupted_twice {
                            if let Some(queued) = queued_user_uuid.take()
                                && user_message_is_queued(&queued)
                            {
                                let queued_sequence = user_turn_sequences
                                    .get(&queued)
                                    .copied()
                                    .unwrap_or(turn_sequence);
                                emit_stream_reply(&queued, true, queued_sequence)?;
                                emit_result(&queued, true, false)?;
                            }
                            emit_stream_reply(user_uuid, true, turn_sequence)?;
                            emit_result(user_uuid, true, false)?;
                        } else if queued_user_uuid
                            .as_deref()
                            .is_some_and(|uuid| !user_message_is_queued(uuid))
                        {
                            // The unstarted prompt was withdrawn before an interrupt could
                            // run it; the new prompt starts on its own.
                            queued_user_uuid = None;
                            emit_stream_reply(user_uuid, true, turn_sequence)?;
                            emit_result(user_uuid, true, false)?;
                        }
                    }
                    "interrupt-cancel-queued-dynamic" | "interrupt-late-active-result"
                        if interrupted_once =>
                    {
                        emit_stream_reply(user_uuid, true, turn_sequence)?;
                        emit_result(user_uuid, true, false)?;
                    }
                    "interrupt-delayed-receipt-queued"
                        if interrupted_once && first_user_uuid.as_deref() != Some(user_uuid) =>
                    {
                        emit_stream_reply(user_uuid, true, turn_sequence)?;
                        emit_result(user_uuid, true, false)?;
                    }
                    "interrupt-stale-abort" if interrupted_once => {
                        emit_system_init(user_uuid, true)?;
                        // Claude may omit the user UUID from the interrupted request's result.
                        emit(
                            json!({
                                "type":"result","subtype":"error_during_execution","is_error":true,
                                "errors":["Request was aborted."],"duration_ms":1,"duration_api_ms":1,
                                "num_turns":1,"total_cost_usd":0.0,"usage":{"input_tokens":1,"output_tokens":0},
                                "uuid":"stale-abort","session_id":SESSION_ID
                            }),
                            false,
                        )?;
                        emit(
                            json!({
                                "type":"assistant","message":{"id":"msg-next","role":"assistant","content":[{"type":"text","text":"second response"}]},
                                "parent_tool_use_id":null,"uuid":"assistant-next","session_id":SESSION_ID,"user_message_uuid":user_uuid
                            }),
                            false,
                        )?;
                        emit_result(user_uuid, true, false)?;
                    }
                    "interrupt-late-active-result"
                    | "interrupt-late-queue-started"
                    | "interrupt-cancel-queued-dynamic"
                    | "interrupt-delayed-receipt"
                    | "interrupt-delayed-receipt-queued"
                    | "interrupt-rate-limit-queue-started"
                    | "cancel-queued-message" => {
                        if first_user_uuid.as_deref() == Some(user_uuid) {
                            emit_system_init(user_uuid, true)?;
                        }
                    }
                    "exit-leaving-stdout-writer" => {
                        emit_system_init(user_uuid, true)?;
                        spawn_version_writer_descendant("version-cancel-writer")?;
                        std::process::exit(0);
                    }
                    "permission-write-block" => {
                        emit_system_init(user_uuid, true)?;
                        let padding = "x".repeat(4 * 1024 * 1024);
                        let permission_input = json!({"command":"true","padding":padding});
                        emit(
                            json!({
                                "type":"assistant","message":{"id":"msg-perm","role":"assistant","model":session_model(),"content":[{"type":"tool_use","id":"toolu_fake000000000000000001","name":"Bash","input":permission_input.clone()}],"stop_reason":null,"stop_sequence":null},"parent_tool_use_id":null,"uuid":"assistant-perm","session_id":SESSION_ID,"user_message_uuid":user_uuid
                            }),
                            false,
                        )?;
                        emit(
                            json!({
                                "type":"control_request","request_id":"req-perm-0001","request":{"subtype":"can_use_tool","tool_name":"Bash","input":permission_input.clone(),"tool_use_id":"toolu_fake000000000000000001"}
                            }),
                            false,
                        )?;
                        let mut byte = [0_u8; 1];
                        input
                            .read_exact(&mut byte)
                            .map_err(|error| error.to_string())?;
                        emit(
                            json!({
                                "type":"control_request","request_id":"req-perm-0001","request":{"subtype":"can_use_tool","tool_name":"Bash","input":permission_input,"tool_use_id":"toolu_fake000000000000000001"}
                            }),
                            false,
                        )?;
                        spawn_stdin_holding_descendant()?;
                        std::process::exit(0);
                    }
                    "permission-write-pause" => {
                        emit_system_init(user_uuid, true)?;
                        let padding = "x".repeat(4 * 1024 * 1024);
                        let permission_input = json!({"command":"true","padding":padding});
                        emit(
                            json!({
                                "type":"assistant","message":{"id":"msg-perm","role":"assistant","model":session_model(),"content":[{"type":"tool_use","id":"toolu_fake000000000000000001","name":"Bash","input":permission_input.clone()}],"stop_reason":null,"stop_sequence":null},"parent_tool_use_id":null,"uuid":"assistant-perm","session_id":SESSION_ID,"user_message_uuid":user_uuid
                            }),
                            false,
                        )?;
                        emit(
                            json!({
                                "type":"control_request","request_id":"req-perm-0001","request":{"subtype":"can_use_tool","tool_name":"Bash","input":permission_input,"tool_use_id":"toolu_fake000000000000000001"}
                            }),
                            false,
                        )?;
                        if input
                            .fill_buf()
                            .map_err(|error| error.to_string())?
                            .is_empty()
                        {
                            return Err("stdin closed before the permission response".to_string());
                        }
                        std::thread::sleep(Duration::from_millis(500));
                    }
                    "permission-allow"
                    | "permission-deny"
                    | "permission-cancel"
                    | "permission-question"
                    | "permission-plan"
                    | "permission-plan-retry" => {
                        let (tool, input) = match script.as_str() {
                            "permission-question" => (
                                "AskUserQuestion",
                                json!({"questions":[{"question":"Which color?", "header":"Color", "allowOther":true}], "context":"original"}),
                            ),
                            "permission-plan" | "permission-plan-retry" => {
                                ("ExitPlanMode", json!({"plan":"Ship"}))
                            }
                            _ => ("Bash", json!({"command":"true"})),
                        };
                        emit_system_init(user_uuid, true)?;
                        emit(
                            json!({
                                "type":"assistant","message":{"id":"msg-perm","role":"assistant","model":session_model(),"content":[{"type":"tool_use","id":"toolu_fake000000000000000001","name":tool,"input":input}],"stop_reason":null,"stop_sequence":null},"parent_tool_use_id":null,"uuid":"assistant-perm","session_id":SESSION_ID,"user_message_uuid":user_uuid
                            }),
                            false,
                        )?;
                        emit(
                            json!({
                                "type":"control_request","request_id":"req-perm-0001","request":{"subtype":"can_use_tool","tool_name":tool,"input":input,"tool_use_id":"toolu_fake000000000000000001"}
                            }),
                            false,
                        )?;
                    }
                    "interrupt"
                    | "interrupt-early-result"
                    | "interrupt-error"
                    | "interrupt-stale-abort"
                        if !interrupted_once =>
                    {
                        emit_system_init(user_uuid, true)?;
                    }
                    "interrupt-second-error" if !interrupted_once => {
                        emit_system_init(user_uuid, true)?;
                    }
                    "result-only" => emit_result(user_uuid, true, false)?,
                    "result-only-successor" => match user_turn_sequence {
                        1 => {
                            // Hold the first turn on a permission so the test can queue
                            // two follow-ups before it completes.
                            emit_system_init(user_uuid, true)?;
                            let input = json!({"command":"true"});
                            emit(
                                json!({
                                    "type":"assistant","message":{"id":"msg-perm","role":"assistant","model":session_model(),"content":[{"type":"tool_use","id":"toolu_fake000000000000000001","name":"Bash","input":input.clone()}],"stop_reason":null,"stop_sequence":null},"parent_tool_use_id":null,"uuid":"assistant-perm","session_id":SESSION_ID,"user_message_uuid":user_uuid
                                }),
                                false,
                            )?;
                            emit(
                                json!({
                                    "type":"control_request","request_id":"req-perm-0001","request":{"subtype":"can_use_tool","tool_name":"Bash","input":input,"tool_use_id":"toolu_fake000000000000000001"}
                                }),
                                false,
                            )?;
                        }
                        2 => {
                            // The first queued follow-up completes without TurnStarted.
                            emit_result(user_uuid, true, false)?;
                        }
                        _ => {
                            emit_stream_reply(user_uuid, true, turn_sequence)?;
                            emit_result(user_uuid, true, false)?;
                        }
                    },
                    "reject-first-turn" => {
                        if first_user_uuid.as_deref() == Some(user_uuid) {
                            // Refuse the run before it starts (no system init / TurnStarted).
                            emit_result(user_uuid, false, true)?;
                        } else {
                            emit_system_init(user_uuid, true)?;
                            emit_stream_reply(user_uuid, true, turn_sequence)?;
                            emit_result(user_uuid, true, false)?;
                        }
                    }
                    "interrupt-no-response" => {
                        // Hold every prompt unstarted: the first keeps the turn running
                        // and a following steer stays queued behind it, while every
                        // interrupt control request goes unanswered.
                    }
                    "interrupt-before-start" => {
                        if !interrupted_once && first_user_uuid.as_deref() == Some(user_uuid) {
                            // Hold the run before its TurnStarted until a Stop interrupts it.
                        } else {
                            emit_system_init(user_uuid, true)?;
                            emit_stream_reply(user_uuid, true, turn_sequence)?;
                            emit_result(user_uuid, true, false)?;
                        }
                    }
                    "queued-start-before-stop" if !interrupted_once => {
                        // Hold the first turn before its start; the gated config request
                        // announces it started while the daemon actor is busy.
                    }
                    "interrupt-replace-merge-steer"
                        if first_user_uuid.as_deref() == Some(user_uuid) =>
                    {
                        // Hold the first prompt before its start until it is replaced.
                    }
                    "interrupt-replace-merge-steer"
                        if frame.get("priority").and_then(Value::as_str) == Some("next")
                            && replacement_user_uuid.is_some() =>
                    {
                        // Claude merges the replacement and the steer into one run tagged
                        // with the steer's UUID and reports both as consumed.
                        let replacement = replacement_user_uuid.take().unwrap_or_default();
                        emit_system_init(user_uuid, true)?;
                        emit_stream_reply(user_uuid, true, turn_sequence)?;
                        emit_merged_result(&replacement, user_uuid)?;
                    }
                    "interrupt-replace-merge-steer"
                        if replacement_user_uuid.is_none()
                            && first_user_uuid.as_deref() != Some(user_uuid) =>
                    {
                        // Hold the interrupting replacement until the steer arrives.
                        replacement_user_uuid = Some(user_uuid.to_string());
                    }
                    "metrics" => {
                        emit_stream_reply(user_uuid, true, turn_sequence)?;
                        emit(
                            json!({
                                "type": "result", "subtype": "success", "is_error": false,
                                "result": "done", "duration_ms": 9000, "duration_api_ms": 6000,
                                "ttft_ms": 800, "num_turns": 3, "total_cost_usd": turn_sequence as f64 * 0.05,
                                "usage": {
                                    "input_tokens": 1000, "output_tokens": 600,
                                    "cache_read_input_tokens": 3000, "cache_creation_input_tokens": 1000
                                },
                                "uuid": format!("result-{turn_sequence}"),
                                "session_id": SESSION_ID, "user_message_uuid": user_uuid
                            }),
                            false,
                        )?;
                    }
                    "stream"
                    | "malformed"
                    | "unknown-id"
                    | "resume"
                    | "close"
                    | "interrupt"
                    | "interrupt-early-result"
                    | "interrupt-error" => {
                        if script == "malformed" {
                            writeln!(io::stdout().lock(), "{{not-json")
                                .map_err(|error| error.to_string())?;
                        }
                        emit_stream_reply(user_uuid, true, turn_sequence)?;
                        emit_result(user_uuid, true, false)?;
                    }
                    "stream-tool" => emit_stream_tool_turn(user_uuid, turn_sequence)?,
                    _ => {
                        emit_stream_reply(user_uuid, false, turn_sequence)?;
                        emit_result(user_uuid, true, false)?;
                    }
                }
            }
            Some("control_response") => {
                if let Some(state) = &mut mcp {
                    state.receive(&frame["response"])?;
                    continue;
                }
                let request_id = frame
                    .get("response")
                    .and_then(|response| response.get("request_id"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if request_id == "req-perm-0001" {
                    let behavior = frame
                        .get("response")
                        .and_then(|response| response.get("response"))
                        .and_then(|response| response.get("behavior"))
                        .and_then(Value::as_str)
                        .unwrap_or("deny");
                    let is_error = behavior != "allow";
                    let output = if is_error { "permission denied" } else { "ok" };
                    let exit_code = if is_error { 1 } else { 0 };
                    emit(
                        json!({
                            "type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_fake000000000000000001","content":output,"is_error":is_error}]},"parent_tool_use_id":null,"uuid":"user-tool-result","session_id":SESSION_ID,"tool_use_result":{"stdout":output,"exit_code":exit_code}
                        }),
                        false,
                    )?;
                    emit_result(
                        current_user_uuid.as_deref().unwrap_or("user-unknown"),
                        true,
                        script == "permission-deny",
                    )?;
                }
            }
            Some("control_request") => {
                let subtype = frame
                    .get("request")
                    .and_then(|request| request.get("subtype"))
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let request_id = frame
                    .get("request_id")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                if subtype == "set_permission_mode" && script == "queued-start-before-stop" {
                    // Announce the held turn's start while the daemon waits on this control
                    // response, then hold the response until the test releases it.
                    let active = first_user_uuid
                        .as_deref()
                        .unwrap_or("user-unknown")
                        .to_string();
                    emit_system_init(&active, true)?;
                    if let Some(directory) = record_dir.as_deref() {
                        wait_for_file_marker(&directory.join("release-config"));
                    }
                    handle_session_config_request(
                        &script,
                        record_dir.as_deref(),
                        subtype,
                        request_id,
                        frame.get("request").unwrap_or(&Value::Null),
                    )?;
                } else if matches!(
                    subtype,
                    "set_model" | "set_permission_mode" | "apply_flag_settings"
                ) {
                    handle_session_config_request(
                        &script,
                        record_dir.as_deref(),
                        subtype,
                        request_id,
                        frame.get("request").unwrap_or(&Value::Null),
                    )?;
                } else if subtype == "rewind_files"
                    && let Some(transcript) = &transcript
                {
                    let response = transcript.rewind_files(&frame["request"]);
                    emit(
                        json!({"type":"control_response","response":{
                            "subtype":"success","request_id":request_id,"response":response
                        }}),
                        false,
                    )?;
                } else if subtype == "stop_task" && script == "stop-gated" {
                    let task = &frame["request"]["task_id"];
                    emit_many_one_write(&[
                        json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":{}}}),
                        json!({"type":"system","subtype":"task_notification","task_id":"other","status":"stopped"}),
                        json!({"type":"system","subtype":"background_tasks_changed","session_id":SESSION_ID,"tasks":[]}),
                    ])?;
                    let gate = record_dir
                        .as_ref()
                        .ok_or("missing record dir")?
                        .join("release");
                    let deadline = std::time::Instant::now() + Duration::from_secs(20);
                    while !gate.exists() {
                        if std::time::Instant::now() >= deadline {
                            return Err("stop gate timed out".into());
                        }
                        std::thread::sleep(std::time::Duration::from_millis(5));
                    }
                    let status = std::fs::read_to_string(gate).map_err(|e| e.to_string())?;
                    emit(
                        json!({"type":"system","subtype":"task_notification","session_id":SESSION_ID,
                        "task_id":task,"status":status}),
                        false,
                    )?;
                } else if subtype == "stop_task" && script == "subagents" {
                    emit_many_one_write(&[
                        json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":{}}}),
                        json!({"type":"system","subtype":"task_notification","session_id":SESSION_ID,
                            "task_id":frame["request"]["task_id"],"tool_use_id":"toolu_bash_1","status":"stopped"}),
                        json!({"type":"system","subtype":"background_tasks_changed","session_id":SESSION_ID,"tasks":[]}),
                    ])?;
                } else if subtype == "interrupt" {
                    if let Some(state) = &mut mcp
                        && matches!(
                            state.pending.as_ref().map(|p| &p.phase),
                            Some(McpPhase::Call { .. } | McpPhase::Relist { .. })
                        )
                    {
                        state.pending = None;
                    }
                    let first_interrupt = !interrupted_once;
                    interrupted_twice = interrupted_once;
                    interrupted_once = true;
                    if script == "interrupt-second-error" && !first_interrupt {
                        emit(
                            json!({"type":"control_response","response":{"subtype":"error","request_id":request_id,"error":"interrupt failed"}}),
                            false,
                        )?;
                    } else if script == "interrupt-error" {
                        emit_result(
                            current_user_uuid.as_deref().unwrap_or("user-unknown"),
                            true,
                            true,
                        )?;
                        emit(
                            json!({"type":"control_response","response":{"subtype":"error","request_id":request_id,"error":"interrupt failed"}}),
                            false,
                        )?;
                    } else if script == "interrupt-no-response" {
                        continue;
                    } else {
                        let cancel_queued = frame
                            .get("request")
                            .and_then(|request| request.get("cancel_queued"))
                            .and_then(Value::as_bool)
                            .unwrap_or(false);
                        let active_user_uuid = if preinit_script {
                            active_preinit_user_uuid
                                .as_deref()
                                .or(first_user_uuid.as_deref())
                                .or(current_user_uuid.as_deref())
                        } else {
                            first_user_uuid.as_deref().or(current_user_uuid.as_deref())
                        }
                        .unwrap_or("user-unknown")
                        .to_string();
                        if script == "interrupt-late-queued-starts" {
                            if first_interrupt {
                                emit(
                                    json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":{"still_queued":[],"cancelled":[]}}}),
                                    false,
                                )?;
                            } else {
                                emit_result(&active_user_uuid, true, false)?;
                                let still_queued = queued_user_uuid
                                    .iter()
                                    .filter(|uuid| user_message_is_queued(uuid))
                                    .cloned()
                                    .collect::<Vec<_>>();
                                emit(
                                    json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":{"still_queued":still_queued,"cancelled":[]}}}),
                                    false,
                                )?;
                            }
                        } else if script == "interrupt-delayed-receipt"
                            || script == "interrupt-delayed-receipt-queued"
                        {
                            emit_result(&active_user_uuid, true, false)?;
                            if let Some(directory) = record_dir.as_deref() {
                                wait_for_file_marker(&directory.join("release-interrupt-receipt"));
                            }
                            emit(
                                json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":{"still_queued":[],"cancelled":[]}}}),
                                false,
                            )?;
                        } else if script == "interrupt-rate-limit-queue-started" || preinit_script {
                            emit_rate_limit_result(&active_user_uuid)?;
                            let started_user_uuid = if preinit_script {
                                queued_preinit_user_uuids
                                    .pop_front()
                                    .filter(|uuid| user_message_is_queued(uuid))
                            } else {
                                queued_user_uuid
                                    .clone()
                                    .filter(|uuid| user_message_is_queued(uuid))
                            };
                            if preinit_script
                                && let Some(started_user_uuid) = started_user_uuid.as_deref()
                            {
                                active_preinit_user_uuid = Some(started_user_uuid.to_string());
                            }
                            if let Some(started_user_uuid) = started_user_uuid.as_deref() {
                                if preinit_script {
                                    let emission_sequence = preinit_stream_event_emissions;
                                    preinit_stream_event_emissions += 1;
                                    let turn_sequence = user_turn_sequences
                                        .get(started_user_uuid)
                                        .copied()
                                        .unwrap_or(0);
                                    emit_preinit_stream_frame(
                                        started_user_uuid,
                                        turn_sequence,
                                        emission_sequence,
                                    )?;
                                } else {
                                    emit_system_init(started_user_uuid, true)?;
                                }
                            }
                            emit(
                                json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":{"still_queued":[],"cancelled":[]}}}),
                                false,
                            )?;
                            if preinit_script
                                && let Some(started_user_uuid) = started_user_uuid.as_deref()
                            {
                                emit_system_init(started_user_uuid, true)?;
                            }
                            std::thread::sleep(Duration::from_millis(100));
                            if let Some(started_user_uuid) = started_user_uuid.as_deref() {
                                emit_interrupted_result(started_user_uuid)?;
                                if preinit_script {
                                    let started_is_active = active_preinit_user_uuid.as_deref()
                                        == Some(started_user_uuid);
                                    if started_is_active {
                                        active_preinit_user_uuid = None;
                                    }
                                }
                            }
                        } else if script == "interrupt-late-active-result" {
                            emit_result(&active_user_uuid, true, false)?;
                            let still_queued = queued_user_uuid.iter().cloned().collect::<Vec<_>>();
                            emit(
                                json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":{"still_queued":still_queued,"cancelled":[]}}}),
                                false,
                            )?;
                        } else if script == "interrupt-late-queue-started" {
                            emit_result(&active_user_uuid, true, false)?;
                            let started_user_uuid = queued_user_uuid.clone();
                            if let Some(started_user_uuid) = started_user_uuid.as_deref() {
                                emit_system_init(started_user_uuid, true)?;
                            }
                            emit(
                                json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":{"still_queued":[],"cancelled":[]}}}),
                                false,
                            )?;
                            std::thread::sleep(Duration::from_millis(100));
                            if let Some(started_user_uuid) = started_user_uuid.as_deref() {
                                emit_interrupted_result(started_user_uuid)?;
                            }
                        } else if script == "interrupt-cancel-queued-dynamic" {
                            let cancelled = if cancel_queued {
                                queued_user_uuid.iter().cloned().collect::<Vec<_>>()
                            } else {
                                Vec::new()
                            };
                            emit(
                                json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":{"still_queued":[],"cancelled":cancelled}}}),
                                false,
                            )?;
                            emit_interrupted_result(&active_user_uuid)?;
                        } else {
                            let mut response = json!({"subtype":"success","request_id":request_id,"response":{"still_queued":[]}});
                            if cancel_queued {
                                response["response"]["cancelled"] = if mcp.is_some() {
                                    Value::Array(
                                        held.drain(..)
                                            .filter_map(|mut prompt| {
                                                prompt.as_object_mut()?.remove("uuid")
                                            })
                                            .collect(),
                                    )
                                } else {
                                    json!(["queued-user-uuid"])
                                };
                            } else if mcp.is_some() {
                                response["response"]["still_queued"] = Value::Array(
                                    held.iter()
                                        .filter_map(|prompt| prompt.get("uuid").cloned())
                                        .collect(),
                                );
                            }
                            if script == "interrupt-early-result" {
                                emit_interrupted_result(
                                    current_user_uuid.as_deref().unwrap_or("user-unknown"),
                                )?;
                            }
                            if script == "permission-cancel" {
                                emit(
                                    json!({"type":"control_cancel_request","request_id":"req-perm-0001"}),
                                    false,
                                )?;
                            }
                            emit(
                                json!({"type":"control_response","response":response}),
                                false,
                            )?;
                            if !matches!(
                                script.as_str(),
                                "interrupt-early-result" | "interrupt-stale-abort"
                            ) {
                                emit_interrupted_result(
                                    current_user_uuid.as_deref().unwrap_or("user-unknown"),
                                )?;
                                if exit_after_interrupt {
                                    return Ok(());
                                }
                            }
                        }
                    }
                } else if subtype == "cancel_async_message" {
                    if script == "cancel-queued-message" {
                        emit_result(
                            first_user_uuid
                                .as_deref()
                                .or(current_user_uuid.as_deref())
                                .unwrap_or("user-unknown"),
                            true,
                            false,
                        )?;
                    }
                    let cancel_response = match script.as_str() {
                        "cancel-false" => json!({"cancelled":false}),
                        "cancel-missing" => json!({}),
                        "cancel-nonbool" => json!({"cancelled":"yes"}),
                        "cancel-queued-message" => json!({"cancelled":true}),
                        // This script models a prompt Claude already took for its next turn.
                        "interrupt-late-queue-started" => json!({"cancelled":false}),
                        _ => {
                            let message_uuid = frame
                                .pointer("/request/message_uuid")
                                .and_then(Value::as_str)
                                .unwrap_or_default();
                            json!({"cancelled": withdraw_user_message(message_uuid)})
                        }
                    };
                    emit(
                        json!({"type":"control_response","response":{"subtype":"success","request_id":request_id,"response":cancel_response}}),
                        false,
                    )?;
                } else {
                    emit(
                        json!({"type":"control_response","response":{"subtype":"error","request_id":request_id,"error":"unsupported fake control request"}}),
                        false,
                    )?;
                }
            }
            Some("control_cancel_request") if script == "permission-cancel" => {
                return Err("host must not cancel a CLI-originated permission request".to_string());
            }
            _ => {}
        }
    }
    if missing_resume.is_some()
        && let Some(directory) = record_dir
    {
        fs::write(directory.join("missing-resume-eof"), "").map_err(|error| error.to_string())?;
    }
    Ok(())
}

/// Returns true only for the upstream SDK supportedModels probe.
enum McpPhase {
    Initialize,
    Initialized,
    List,
    Relist { user: String, turn: u64 },
    Call { user: String, tool_id: String },
}

struct PendingMcp {
    outer: String,
    rpc: Option<u64>,
    server: String,
    phase: McpPhase,
}

// Serialize discovery and turns, but keep reading stdin for controls between steps.
#[derive(Default)]
struct FakeMcp {
    remaining: std::collections::BTreeSet<String>,
    pending: Option<PendingMcp>,
    outer_sequence: u64,
    rpc_sequence: u64,
}

impl FakeMcp {
    fn start(request: &Value) -> Result<Self, String> {
        let mut state = Self::default();
        if let Some(servers) = request["mcpServers"].as_object() {
            for (name, server) in servers {
                if server["type"] == "sdk" {
                    state.remaining.insert(name.clone());
                }
            }
        }
        if let Some(servers) = request["sdkMcpServers"].as_array() {
            for server in servers {
                if let Some(name) = server.as_str().or_else(|| server["name"].as_str()) {
                    state.remaining.insert(name.to_owned());
                }
            }
        }
        state.discover_next()?;
        Ok(state)
    }

    fn discover_next(&mut self) -> Result<(), String> {
        let Some(server) = self.remaining.pop_first() else {
            return Ok(());
        };
        self.send(
            server,
            McpPhase::Initialize,
            json!({
                "protocolVersion":"2025-03-26","capabilities":{},
                "clientInfo":{"name":"fake-claude","version":"2.1.326"}
            }),
        )
    }

    fn send(&mut self, server: String, phase: McpPhase, params: Value) -> Result<(), String> {
        let method = match phase {
            McpPhase::Initialize => "initialize",
            McpPhase::Initialized => "notifications/initialized",
            McpPhase::List | McpPhase::Relist { .. } => "tools/list",
            McpPhase::Call { .. } => "tools/call",
        };
        self.outer_sequence += 1;
        let outer = format!("mc-{}", self.outer_sequence);
        let mut message = json!({"jsonrpc":"2.0","method":method});
        let rpc = if matches!(phase, McpPhase::Initialized) {
            None
        } else {
            self.rpc_sequence += 1;
            message["id"] = json!(self.rpc_sequence);
            message["params"] = params;
            Some(self.rpc_sequence)
        };
        emit(
            json!({"type":"control_request","request_id":outer,"request":{
                "subtype":"mcp_message","server_name":server,"message":message
            }}),
            false,
        )?;
        self.pending = Some(PendingMcp {
            outer,
            rpc,
            server,
            phase,
        });
        Ok(())
    }

    fn receive(&mut self, response: &Value) -> Result<(), String> {
        let Some(pending) = &self.pending else {
            return Ok(());
        };
        if response["request_id"] != pending.outer {
            return Ok(());
        }
        let rpc = &response["response"]["mcp_response"];
        let error = match response["subtype"].as_str() {
            Some("error") => Some(response["error"].as_str().unwrap_or("MCP control error")),
            Some("success")
                if rpc["id"] == json!(pending.rpc) || (pending.rpc.is_none() && rpc["id"] == 0) =>
            {
                rpc["error"]["message"].as_str()
            }
            _ => return Ok(()),
        };
        let PendingMcp { server, phase, .. } = self.pending.take().unwrap();
        let result = &rpc["result"];
        match phase {
            McpPhase::Call { user, tool_id } => {
                let content = error.map_or_else(|| result["content"].clone(), Value::from);
                let failed = error.is_some() || result["isError"] == true;
                emit(
                    json!({
                        "type":"user","message":{"role":"user","content":[{
                            "type":"tool_result","tool_use_id":tool_id,"content":content,"is_error":failed
                        }]},"parent_tool_use_id":null,"uuid":format!("result-{tool_id}"),
                        "session_id":SESSION_ID,"user_message_uuid":user
                    }),
                    false,
                )?;
                emit(
                    json!({
                        "type":"assistant","message":{"id":format!("msg-after-{tool_id}"),"role":"assistant",
                        "model":session_model(),"content":[{"type":"text","text":"done"}],"stop_reason":"end_turn","stop_sequence":null},
                        "parent_tool_use_id":null,"uuid":format!("after-{tool_id}"),"session_id":SESSION_ID,"user_message_uuid":user
                    }),
                    false,
                )?;
                emit_result(&user, true, false)
            }
            McpPhase::Relist { user, turn } => {
                emit_stream_reply(&user, true, turn)?;
                emit_result(&user, true, error.is_some())
            }
            _ if error.is_some() => self.discover_next(),
            McpPhase::Initialize => self.send(server, McpPhase::Initialized, Value::Null),
            McpPhase::Initialized => self.send(server, McpPhase::List, json!({})),
            McpPhase::List => {
                if let Some(tools) = result["tools"].as_array() {
                    let names = tools
                        .iter()
                        .filter_map(|tool| tool["name"].as_str().map(str::to_owned))
                        .collect();
                    with_session_config(|config| config.mcp_servers.insert(server, names));
                }
                self.discover_next()
            }
        }
    }

    fn turn(&mut self, content: &Value, user: &str, turn: u64) -> Result<(), String> {
        if let Some(server) = mcp_text(content).and_then(|text| text.strip_prefix("mcp-list:"))
            && with_session_config(|config| config.mcp_servers.contains_key(server))
        {
            return self.send(
                server.to_owned(),
                McpPhase::Relist {
                    user: user.to_owned(),
                    turn,
                },
                json!({}),
            );
        }
        let Some((server, tool, input)) = mcp_prompt(content).filter(|(server, _, _)| {
            with_session_config(|config| config.mcp_servers.contains_key(*server))
        }) else {
            emit_stream_reply(user, true, turn)?;
            return emit_result(user, true, false);
        };
        emit_system_init(user, true)?;
        let tool_id = format!("toolu_mcp_{turn}");
        let name = format!("mcp__{server}__{tool}");
        let message_id = format!("msg-{tool_id}");
        let events = [
            json!({"type":"message_start","message":{"id":message_id,"role":"assistant","model":session_model(),"content":[]}}),
            json!({"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":tool_id,"name":name,"input":{}}}),
            json!({"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":input.to_string()}}),
            json!({"type":"content_block_stop","index":0}),
        ];
        for (index, event) in events.into_iter().enumerate() {
            emit(
                json!({"type":"stream_event","event":event,"parent_tool_use_id":null,
                "uuid":stream_event_uuid(turn,index as u64),"session_id":SESSION_ID,"user_message_uuid":user}),
                false,
            )?;
        }
        emit(
            json!({"type":"assistant","message":{"id":message_id,"role":"assistant","model":session_model(),
            "content":[{"type":"tool_use","id":tool_id,"name":name,"input":input}],"stop_reason":"tool_use","stop_sequence":null},
            "parent_tool_use_id":null,"uuid":format!("assistant-{tool_id}"),"session_id":SESSION_ID,"user_message_uuid":user}),
            false,
        )?;
        self.send(
            server.to_owned(),
            McpPhase::Call {
                user: user.to_owned(),
                tool_id,
            },
            json!({"name":tool,"arguments":input}),
        )
    }
}

fn mcp_text(content: &Value) -> Option<&str> {
    content
        .as_str()
        .or_else(|| content.as_array()?.first()?["text"].as_str())
}

fn mcp_prompt(content: &Value) -> Option<(&str, &str, Value)> {
    let (target, args) = mcp_text(content)?.strip_prefix("mcp:")?.split_once(' ')?;
    let (server, tool) = target.split_once(':')?;
    Some((server, tool, serde_json::from_str(args).ok()?))
}

fn validate_streaming_args(args: &[String]) -> Result<bool, String> {
    let prefix = [
        "--output-format",
        "stream-json",
        "--verbose",
        "--input-format",
        "stream-json",
    ];
    if args.len() < prefix.len()
        || !args
            .iter()
            .take(prefix.len())
            .zip(prefix.iter())
            .all(|(actual, expected)| actual == expected)
    {
        return Err(format!("missing fixed streaming argv prefix: {args:?}"));
    }
    let upstream_discovery = args[prefix.len()..]
        == [
            "--tools=",
            "--setting-sources=user",
            "--strict-mcp-config",
            "--no-session-persistence",
            "--settings",
            r#"{"disableAllHooks":true}"#,
        ];
    if !upstream_discovery
        && !args
            .iter()
            .any(|arg| arg == "--permission-prompt-tool=stdio")
    {
        return Err(
            "missing --permission-prompt-tool=stdio for the stdio permission channel".to_string(),
        );
    }
    if args.iter().any(|arg| arg == "--print") {
        return Err("--print must not be used on the bidirectional stream-json path".to_string());
    }
    if args
        .iter()
        .any(|arg| arg == "--dangerously-skip-permissions")
    {
        return Err("bypass permissions must never be enabled".to_string());
    }
    let expect_value = |flag: &str, allowed: &[&str]| -> Result<(), String> {
        match flag_value(args, flag) {
            Some(value) if !allowed.contains(&value.as_str()) => {
                Err(format!("unexpected {flag} value `{value}`"))
            }
            _ => Ok(()),
        }
    };
    expect_value("--effort", &EFFORT_LEVELS)?;
    expect_value("--thinking", &["adaptive", "disabled"])?;
    expect_value("--thinking-display", &["summarized", "omitted"])?;
    expect_value("--permission-mode", &PERMISSION_MODES)?;
    if flag_value(args, "--thinking-display").is_some()
        && flag_value(args, "--thinking").as_deref() == Some("disabled")
    {
        return Err("--thinking-display must not accompany --thinking=disabled".to_string());
    }
    Ok(upstream_discovery)
}

/// A flag's value in either `--flag=value` or `--flag value` form.
fn flag_value(args: &[String], flag: &str) -> Option<String> {
    let joined = format!("{flag}=");
    args.iter().enumerate().find_map(|(index, arg)| {
        if let Some(value) = arg.strip_prefix(&joined) {
            Some(value.to_string())
        } else if arg == flag {
            args.get(index + 1).cloned()
        } else {
            None
        }
    })
}

/// The `--settings <json|path>` object, validated like Claude Code's flag layer.
fn launch_flag_settings(args: &[String]) -> Result<serde_json::Map<String, Value>, String> {
    let Some(raw) = flag_value(args, "--settings") else {
        return Ok(serde_json::Map::new());
    };
    let trimmed = raw.trim();
    let contents = if trimmed.starts_with('{') {
        trimmed.to_string()
    } else {
        let path = trimmed
            .strip_prefix("~/")
            .and_then(|relative| std::env::home_dir().map(|home| home.join(relative)))
            .unwrap_or_else(|| PathBuf::from(trimmed));
        fs::read_to_string(&path).map_err(|error| {
            format!(
                "failed to read --settings file `{}`: {error}",
                path.display()
            )
        })?
    };
    let value: Value = serde_json::from_str(&contents)
        .map_err(|error| format!("invalid --settings JSON: {error}"))?;
    let Value::Object(settings) = value else {
        return Err("--settings must be a JSON object".to_string());
    };
    validate_flag_settings(&settings)?;
    Ok(settings)
}

/// The checks behind Claude Code's `apply_flag_settings` error strings.
fn validate_flag_settings(settings: &serde_json::Map<String, Value>) -> Result<(), String> {
    if let Some(ultracode) = settings.get("ultracode")
        && !ultracode.is_boolean()
        && !ultracode.is_null()
    {
        return Err("apply_flag_settings: ultracode must be a boolean".to_string());
    }
    if let Some(fast_mode) = settings.get("fastMode")
        && !fast_mode.is_boolean()
        && !fast_mode.is_null()
    {
        return Err("apply_flag_settings: fastMode must be a boolean".to_string());
    }
    match settings.get("effortLevel") {
        None | Some(Value::Null) => Ok(()),
        Some(Value::String(level)) if EFFORT_LEVELS.contains(&level.as_str()) => Ok(()),
        Some(Value::String(level)) => Err(format!(
            "apply_flag_settings: unrecognized effortLevel `{level}`"
        )),
        Some(_) => Err("apply_flag_settings: effortLevel must be a string or null".to_string()),
    }
}

fn handle_session_config_request(
    script: &str,
    record_dir: Option<&std::path::Path>,
    subtype: &str,
    request_id: &str,
    request: &Value,
) -> Result<(), String> {
    if script == "controls-silent" {
        return Ok(());
    }
    if script == "controls-unsupported"
        || (script == "permission-plan-retry" && request_id == "req-mode-0001")
    {
        return emit(
            json!({"type":"control_response","response":{"subtype":"error","request_id":request_id,"error":format!("Unsupported control request subtype: {subtype}"),"error_code":"unsupported_subtype"}}),
            false,
        );
    }
    let outcome = with_session_config(|config| -> Result<(), String> {
        match subtype {
            "set_model" => {
                config.model = match request.get("model") {
                    None => MODEL.to_string(),
                    Some(Value::String(model)) if !model.trim().is_empty() => model.clone(),
                    Some(_) => {
                        return Err("set_model: model must be a non-empty string".to_string());
                    }
                };
            }
            "set_permission_mode" => {
                let mode = request
                    .get("mode")
                    .and_then(Value::as_str)
                    .filter(|mode| PERMISSION_MODES.contains(mode))
                    .ok_or_else(|| "set_permission_mode: invalid mode".to_string())?;
                if mode == "bypassPermissions" && !config.allow_bypass {
                    return Err(
                        "Cannot set permission mode to bypassPermissions because the session was not launched with --allow-dangerously-skip-permissions"
                            .to_string(),
                    );
                }
                config.permission_mode = mode.to_string();
            }
            _ => {
                let Some(Value::Object(settings)) = request.get("settings") else {
                    return Err(
                        "apply_flag_settings requires `settings` to be an object".to_string()
                    );
                };
                validate_flag_settings(settings)?;
                for (key, value) in settings {
                    if value.is_null() {
                        config.flag_settings.remove(key);
                    } else {
                        config.flag_settings.insert(key.clone(), value.clone());
                    }
                }
            }
        }
        Ok(())
    });
    if let Some(directory) = record_dir {
        let state = with_session_config(|config| {
            json!({
                "model": config.model,
                "permissionMode": config.permission_mode,
                "flagSettings": Value::Object(config.flag_settings.clone()),
            })
        });
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(directory.join("controls.jsonl"))
            .map_err(|error| error.to_string())?;
        let entry = json!({
            "subtype": subtype,
            "request": request,
            "accepted": outcome.is_ok(),
            "state": state,
        });
        writeln!(file, "{entry}").map_err(|error| error.to_string())?;
    }
    // Answers `set_model` only after the change is recorded and some time has passed, so a
    // test can act while a config bundle waits on its first step.
    if script == "controls-slow-model" && subtype == "set_model" {
        std::thread::sleep(Duration::from_millis(800));
    }
    match outcome {
        Ok(()) => emit(
            json!({"type":"control_response","response":{"subtype":"success","request_id":request_id}}),
            false,
        ),
        Err(error) => emit(
            json!({"type":"control_response","response":{"subtype":"error","request_id":request_id,"error":error}}),
            false,
        ),
    }
}

fn is_workspace_prompt(content: &Value) -> bool {
    const MARKER: &str = "You must respond with JSON only that matches this JSON Schema:";
    let matches = |text: &str| {
        let Some((prompt, schema)) = text.rsplit_once(MARKER) else {
            return false;
        };
        let schema = schema
            .split("\n\nPrevious response was invalid with validation errors:")
            .next()
            .unwrap_or_default();
        let Ok(schema) = serde_json::from_str::<Value>(schema) else {
            return false;
        };
        prompt.contains("Generate a title and a git branch name for a coding agent from the user prompt and attachments.")
            && schema["title"] == "BranchName"
            && schema["type"] == "object"
            && schema["properties"]["title"]["type"] == "string"
            && schema["properties"]["branch"]["type"] == "string"
    };
    content.as_str().is_some_and(matches)
        || content.as_array().is_some_and(|blocks| {
            blocks
                .iter()
                .any(|block| block["text"].as_str().is_some_and(matches))
        })
}

/// Reject user content Claude Code would not accept: content is a string or
/// an array of `text` / base64 `image` blocks.
fn validate_user_content(frame: &Value) -> Result<(), String> {
    let content = frame
        .get("message")
        .and_then(|message| message.get("content"))
        .ok_or_else(|| "user frame has no message.content".to_string())?;
    let blocks = match content {
        Value::String(_) => return Ok(()),
        Value::Array(blocks) if !blocks.is_empty() => blocks,
        _ => return Err("user message.content must be a string or a non-empty array".to_string()),
    };
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") if block.get("text").is_some_and(Value::is_string) => {}
            Some("image") => {
                let source = block
                    .get("source")
                    .ok_or_else(|| "image block has no source".to_string())?;
                let media_type = source.get("media_type").and_then(Value::as_str);
                let data = source
                    .get("data")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                let base64 = data
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'='));
                if source.get("type").and_then(Value::as_str) != Some("base64")
                    || !media_type.is_some_and(|media_type| IMAGE_MEDIA_TYPES.contains(&media_type))
                    || data.is_empty()
                    || !base64
                {
                    return Err(format!("invalid image block: {block}"));
                }
            }
            _ => return Err(format!("unsupported user content block: {block}")),
        }
    }
    Ok(())
}

/// Only the rewind script writes transcripts, and only under an explicit test root.
struct RewindTranscript {
    id: String,
    cwd: PathBuf,
    path: PathBuf,
    parent: Option<String>,
    users: HashSet<String>,
}

impl RewindTranscript {
    fn open(args: &[String]) -> Result<Self, String> {
        let root = env::var_os("CLAUDE_CONFIG_DIR")
            .filter(|value| !value.is_empty())
            .ok_or("rewind requires CLAUDE_CONFIG_DIR")?;
        let cwd = env::current_dir().map_err(|error| error.to_string())?;
        let dir = paseo_agent::claude_project_dir(root.as_ref(), &cwd);
        fs::create_dir_all(&dir).map_err(|error| error.to_string())?;
        let resume = flag_value(args, "--resume");
        let id = resume
            .clone()
            .or_else(|| flag_value(args, "--session-id"))
            .unwrap_or_else(|| Uuid::new_v4().to_string());
        if id.is_empty() || id.contains(['/', '\\']) {
            return Err("invalid rewind session id".into());
        }
        let path = dir.join(format!("{id}.jsonl"));
        let mut parent = None;
        let mut users = HashSet::new();
        if resume.is_some() {
            let contents = fs::read_to_string(&path).map_err(|error| error.to_string())?;
            for line in contents.lines() {
                let Ok(row) = serde_json::from_str::<Value>(line) else {
                    continue;
                };
                let Some(uuid) = row["uuid"].as_str() else {
                    continue;
                };
                if row["isSidechain"] == true {
                    continue;
                }
                match row["type"].as_str() {
                    Some("user") => {
                        if row["isMeta"] != true
                            && row["toolUseResult"].is_null()
                            && row["message"]["content"][0]["type"] != "tool_result"
                        {
                            users.insert(uuid.to_owned());
                        }
                    }
                    Some("assistant" | "system" | "attachment") => {}
                    _ => continue,
                }
                parent = Some(uuid.to_owned());
            }
        }
        Ok(Self {
            id,
            cwd,
            path,
            parent,
            users,
        })
    }

    fn turn(&mut self, user_uuid: &str, message: &Value) -> Result<(), String> {
        let reply = format!("prior turns: {}", self.users.len());
        let assistant_uuid = Uuid::new_v4().to_string();
        let answer = json!({
            "id":format!("msg-{assistant_uuid}"),"role":"assistant","model":session_model(),
            "content":[{"type":"text","text":reply}],"stop_reason":"end_turn"
        });
        let mut file = OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.path)
            .map_err(|error| error.to_string())?;
        for (kind, uuid, body) in [
            ("user", user_uuid, message),
            ("assistant", assistant_uuid.as_str(), &answer),
        ] {
            let row = json!({
                "type":kind,"uuid":uuid,"parentUuid":self.parent,"sessionId":self.id,
                "cwd":self.cwd,"isSidechain":false,"message":body,
                "timestamp":format!("2026-01-01T00:{:02}:{:02}.000Z",self.users.len() % 60, u8::from(kind == "assistant"))
            });
            writeln!(file, "{row}").map_err(|error| error.to_string())?;
            self.parent = Some(uuid.to_owned());
        }
        self.users.insert(user_uuid.to_owned());
        emit_system_init_for(&self.id, user_uuid, true)?;
        emit_many_one_write(&[
            json!({"type":"assistant","message":answer,"parent_tool_use_id":null,
                "uuid":assistant_uuid,"session_id":self.id,"user_message_uuid":user_uuid}),
            json!({"type":"result","subtype":"success","is_error":false,"result":reply,
                "duration_ms":1,"duration_api_ms":1,"num_turns":1,"total_cost_usd":0.0,
                "usage":{"input_tokens":1,"output_tokens":1},"uuid":Uuid::new_v4().to_string(),
                "session_id":self.id,"user_message_uuid":user_uuid}),
        ])
    }

    fn rewind_files(&self, request: &Value) -> Value {
        let behavior = env::var("PASEO_FAKE_CLAUDE_REWIND_FILES").unwrap_or_default();
        if behavior == "malformed" {
            return json!({});
        }
        if behavior != "reject"
            && request["dry_run"] == false
            && env::var("CLAUDE_CODE_ENABLE_SDK_FILE_CHECKPOINTING").as_deref() == Ok("true")
            && request["user_message_id"]
                .as_str()
                .is_some_and(|id| self.users.contains(id))
        {
            json!({"canRewind":true})
        } else {
            json!({"canRewind":false,"error":"No file checkpoint found"})
        }
    }
}

fn emit_system_init(user_uuid: &str, capabilities: bool) -> Result<(), String> {
    emit_system_init_for(SESSION_ID, user_uuid, capabilities)
}

fn emit_system_init_for(
    session_id: &str,
    user_uuid: &str,
    capabilities: bool,
) -> Result<(), String> {
    let capabilities = if capabilities {
        json!(["interrupt_receipt_v1", "interrupt_cancel_queued_v1"])
    } else {
        json!([])
    };
    let (model, permission_mode, tools, servers) = with_session_config(|config| {
        let mut tools = vec![String::from("Bash"), String::from("Read")];
        let mut servers = Vec::new();
        for (server, names) in &config.mcp_servers {
            servers.push(json!({"name":server,"status":"connected"}));
            tools.extend(names.iter().map(|name| format!("mcp__{server}__{name}")));
        }
        (
            config.model.clone(),
            config.permission_mode.clone(),
            tools,
            servers,
        )
    });
    emit(
        json!({
            "type":"system","subtype":"init","uuid":"system-init","session_id":session_id,"claude_code_version":"2.1.326","model":model,"cwd":env::current_dir().map_err(|error| error.to_string())?.display().to_string(),"apiKeySource":"none","tools":tools,"mcp_servers":servers,"slash_commands":[],"output_style":"default","skills":[],"plugins":[],"permissionMode":permission_mode,"capabilities":capabilities,
            "user_message_uuid":user_uuid
        }),
        false,
    )
}

fn stream_event_uuid(turn_sequence: u64, event_index: u64) -> String {
    format!(
        "00000000-0000-4000-8000-{:08x}{:04x}",
        turn_sequence & 0xffff_ffff,
        event_index & 0xffff
    )
}

/// The text of a streamed reply and its two `text_delta` chunks: "Hello world" ("Hello",
/// " world"), or `PASEO_FAKE_CLAUDE_REPLY` split after its first line, so tests can stream a
/// Markdown reply.
fn stream_reply() -> (String, String, String) {
    match env::var("PASEO_FAKE_CLAUDE_REPLY") {
        Ok(reply) if !reply.is_empty() => {
            let split = reply.find('\n').map_or(reply.len(), |index| index + 1);
            let (head, tail) = reply.split_at(split);
            (reply.clone(), head.to_string(), tail.to_string())
        }
        _ => (
            "Hello world".to_string(),
            "Hello".to_string(),
            " world".to_string(),
        ),
    }
}

fn emit_stream_reply(user_uuid: &str, partial: bool, turn_sequence: u64) -> Result<(), String> {
    emit_system_init(user_uuid, true)?;
    let (reply, head, tail) = stream_reply();
    if partial {
        let frames = vec![
            json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"msg-stream","role":"assistant","model":session_model(),"content":[]}},"parent_tool_use_id":null,"uuid":stream_event_uuid(turn_sequence, 0),"session_id":SESSION_ID,"user_message_uuid":user_uuid}),
            json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}},"parent_tool_use_id":null,"uuid":stream_event_uuid(turn_sequence, 1),"session_id":SESSION_ID}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":head}},"parent_tool_use_id":null,"uuid":stream_event_uuid(turn_sequence, 2),"session_id":SESSION_ID}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":tail}},"parent_tool_use_id":null,"uuid":stream_event_uuid(turn_sequence, 3),"session_id":SESSION_ID}),
            json!({"type":"stream_event","event":{"type":"content_block_start","index":1,"content_block":{"type":"thinking","thinking":""}},"parent_tool_use_id":null,"uuid":stream_event_uuid(turn_sequence, 4),"session_id":SESSION_ID}),
            json!({"type":"stream_event","event":{"type":"content_block_delta","index":1,"delta":{"type":"thinking_delta","thinking":"short reasoning"}},"parent_tool_use_id":null,"uuid":stream_event_uuid(turn_sequence, 5),"session_id":SESSION_ID}),
            json!({"type":"stream_event","event":{"type":"message_stop"},"parent_tool_use_id":null,"uuid":stream_event_uuid(turn_sequence, 6),"session_id":SESSION_ID}),
        ];
        if env::var("PASEO_FAKE_CLAUDE_CHUNK_MODE").unwrap_or_default() == "single" {
            emit_many_one_write(&frames)?;
        } else {
            for frame in frames {
                emit(frame, false)?;
            }
        }
    }
    emit(
        json!({
            "type":"assistant","message":{"id":"msg-stream","role":"assistant","model":session_model(),"content":[{"type":"text","text":reply}],"stop_reason":null,"stop_sequence":null},"parent_tool_use_id":null,"uuid":"assistant-stream-text","session_id":SESSION_ID,"user_message_uuid":user_uuid
        }),
        false,
    )?;
    emit(
        json!({
            "type":"assistant","message":{"id":"msg-stream","role":"assistant","model":session_model(),"content":[{"type":"thinking","thinking":"short reasoning","signature":"fake-signature"}],"stop_reason":null,"stop_sequence":null},"parent_tool_use_id":null,"uuid":"assistant-stream-thinking","session_id":SESSION_ID
        }),
        false,
    )
}

fn emit_subagent_turn(user_uuid: &str) -> Result<(), String> {
    emit_system_init(user_uuid, true)?;
    let assistant = |id: &str, parent: Option<&str>, block: Value| {
        json!({
            "type":"assistant","uuid":id,"session_id":SESSION_ID,"user_message_uuid":user_uuid,
            "parent_tool_use_id":parent,
            "message":{"role":"assistant","model":session_model(),"id":id,"content":[block]}
        })
    };
    emit_many_one_write(&[
        assistant(
            "launch-task",
            None,
            json!({
                "type":"tool_use","id":"toolu_task_1","name":"Task",
                "input":{"description":"Inspect files","prompt":"List the files","subagent_type":"general-purpose"}
            }),
        ),
        json!({"type":"system","subtype":"task_started","session_id":SESSION_ID,
            "task_type":"local_agent","task_id":"agent-1","tool_use_id":"toolu_task_1",
            "description":"Inspect files","prompt":"List the files","subagent_type":"general-purpose"}),
        json!({"type":"control_request","request_id":"observe-child","request":{
            "subtype":"hook_callback","callback_id":"hook_0","tool_use_id":"child-tool",
            "input":{"hook_event_name":"PreToolUse","agent_id":"agent-1","effort":{"level":"xhigh"}}
        }}),
        assistant(
            "child-text",
            Some("toolu_task_1"),
            json!({"type":"text","text":"Child found README.md"}),
        ),
        assistant(
            "launch-bash",
            None,
            json!({
                "type":"tool_use","id":"toolu_bash_1","name":"Bash",
                "input":{"description":"Wait briefly","command":"sleep 20","run_in_background":true}
            }),
        ),
        json!({"type":"system","subtype":"task_started","session_id":SESSION_ID,
            "task_type":"local_bash","task_id":"bash-1","tool_use_id":"toolu_bash_1"}),
        json!({"type":"system","subtype":"background_tasks_changed","session_id":SESSION_ID,
            "tasks":[{"task_type":"local_bash","task_id":"bash-1"}]}),
        json!({"type":"system","subtype":"task_notification","session_id":SESSION_ID,
            "task_id":"agent-1","tool_use_id":"toolu_task_1","status":"completed"}),
        json!({"type":"user","uuid":"task-result","session_id":SESSION_ID,"parent_tool_use_id":null,
            "message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_task_1",
                "content":"Inspection complete","is_error":false}]}}),
        assistant(
            "parent-text",
            None,
            json!({"type":"text","text":"Parent finished"}),
        ),
        json!({"type":"control_request","request_id":"observe-stop","request":{
            "subtype":"hook_callback","callback_id":"hook_3",
            "input":{"hook_event_name":"Stop","session_crons":[{"recurring":true}]}
        }}),
    ])?;
    emit_result(user_uuid, true, false)
}

fn emit_stream_tool_turn(user_uuid: &str, turn_sequence: u64) -> Result<(), String> {
    emit_system_init(user_uuid, true)?;
    let frames = [
        json!({"type":"stream_event","event":{"type":"message_start","message":{"id":"msg-tool","role":"assistant","model":session_model(),"content":[]}},"parent_tool_use_id":null,"uuid":stream_event_uuid(turn_sequence, 0),"session_id":SESSION_ID,"user_message_uuid":user_uuid}),
        json!({"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_fake000000000000000002","name":"Bash","input":{}}},"parent_tool_use_id":null,"uuid":stream_event_uuid(turn_sequence, 1),"session_id":SESSION_ID}),
        json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"ec"}},"parent_tool_use_id":null,"uuid":stream_event_uuid(turn_sequence, 2),"session_id":SESSION_ID}),
        json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"ho hi\"}"}},"parent_tool_use_id":null,"uuid":stream_event_uuid(turn_sequence, 3),"session_id":SESSION_ID}),
        json!({"type":"stream_event","event":{"type":"content_block_stop","index":0},"parent_tool_use_id":null,"uuid":stream_event_uuid(turn_sequence, 4),"session_id":SESSION_ID}),
    ];
    emit_many_one_write(&frames)?;
    emit(
        json!({
            "type":"assistant","message":{"id":"msg-tool","role":"assistant","model":session_model(),"content":[{"type":"tool_use","id":"toolu_fake000000000000000002","name":"Bash","input":{"command":"echo hi"}}],"stop_reason":"tool_use","stop_sequence":null},"parent_tool_use_id":null,"uuid":"assistant-tool","session_id":SESSION_ID,"user_message_uuid":user_uuid
        }),
        false,
    )?;
    emit(
        json!({
            "type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_fake000000000000000002","content":"hi","is_error":false}]},"parent_tool_use_id":null,"uuid":"user-tool-result-stream","session_id":SESSION_ID,"tool_use_result":{"stdout":"hi","exit_code":0}
        }),
        false,
    )?;
    emit_result(user_uuid, true, false)
}

fn emit_preinit_stream_frame(
    user_uuid: &str,
    turn_sequence: u64,
    emission_sequence: u64,
) -> Result<(), String> {
    let event_index = 0x8000 + (emission_sequence & 0x7fff);
    emit(
        json!({"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"queued"}},"parent_tool_use_id":null,"uuid":stream_event_uuid(turn_sequence, event_index),"session_id":SESSION_ID,"user_message_uuid":user_uuid}),
        false,
    )
}

fn emit_rate_limit_result(user_uuid: &str) -> Result<(), String> {
    emit(
        json!({
            "type":"result","subtype":"error_during_execution","is_error":true,"errors":["rate limit exceeded"],"result":"","duration_ms":1,"duration_api_ms":1,"num_turns":1,"total_cost_usd":0.0,"usage":{"input_tokens":1,"output_tokens":0},"uuid":"result-rate-limit","session_id":SESSION_ID,"user_message_uuid":user_uuid
        }),
        false,
    )
}

fn emit_interrupted_result(user_uuid: &str) -> Result<(), String> {
    emit(
        json!({
            "type":"result","subtype":"error_during_execution","is_error":true,"errors":["interrupted"],"result":"","duration_ms":1,"duration_api_ms":1,"num_turns":1,"total_cost_usd":0.0,"usage":{"input_tokens":1,"output_tokens":0},"uuid":"result-interrupted","session_id":SESSION_ID,"user_message_uuid":user_uuid
        }),
        false,
    )
}

fn emit_untagged_result() -> Result<(), String> {
    emit(
        json!({
            "type":"result","subtype":"success","is_error":false,"result":"done","duration_ms":1,"duration_api_ms":1,"num_turns":1,"total_cost_usd":0.001,"usage":{"input_tokens":3,"output_tokens":2},"uuid":"result-untagged","session_id":SESSION_ID
        }),
        false,
    )
}

fn emit_merged_result(consumed: &str, primary: &str) -> Result<(), String> {
    emit(
        json!({
            "type":"result","subtype":"success","is_error":false,"result":"done","duration_ms":1,"duration_api_ms":1,"ttft_ms":1,"num_turns":1,"total_cost_usd":0.001,"usage":{"input_tokens":3,"output_tokens":2,"cache_read_input_tokens":1,"cache_creation_input_tokens":0},"uuid":"result-merged","session_id":SESSION_ID,"user_message_uuid":primary,"user_message_uuids":[consumed, primary]
        }),
        false,
    )
}

fn emit_result(user_uuid: &str, success: bool, failed: bool) -> Result<(), String> {
    if success && !failed {
        emit(
            json!({
                "type":"result","subtype":"success","is_error":false,"result":"done","duration_ms":1,"duration_api_ms":1,"ttft_ms":1,"num_turns":1,"total_cost_usd":0.001,"usage":{"input_tokens":3,"output_tokens":2,"cache_read_input_tokens":1,"cache_creation_input_tokens":0},"uuid":"result-success","session_id":SESSION_ID,"user_message_uuid":user_uuid
            }),
            false,
        )
    } else {
        emit(
            json!({
                "type":"result","subtype":"error_during_execution","is_error":true,"errors":["permission denied"],"duration_ms":1,"duration_api_ms":1,"num_turns":1,"total_cost_usd":0.0,"usage":{"input_tokens":1,"output_tokens":0},"uuid":"result-error","session_id":SESSION_ID,"user_message_uuid":user_uuid
            }),
            false,
        )
    }
}

fn emit_many_one_write(frames: &[Value]) -> Result<(), String> {
    let mut encoded = Vec::new();
    let partial_messages = with_session_config(|config| config.partial_messages);
    for frame in frames {
        if let Some(user_uuid) = frame.get("user_message_uuid").and_then(Value::as_str) {
            start_user_message(user_uuid);
        }
        if let Some(user_uuids) = frame.get("user_message_uuids").and_then(Value::as_array) {
            for user_uuid in user_uuids.iter().filter_map(Value::as_str) {
                start_user_message(user_uuid);
            }
        }
        if !partial_messages && frame["type"] == "stream_event" {
            continue;
        }
        serde_json::to_writer(&mut encoded, frame).map_err(|error| error.to_string())?;
        encoded.push(b'\n');
    }
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(&encoded)
        .map_err(|error| error.to_string())?;
    stdout.flush().map_err(|error| error.to_string())
}

fn emit(frame: Value, _unused: bool) -> Result<(), String> {
    emit_many_one_write(&[frame])
}

fn initialize_response(initialize_id: &str) -> Value {
    json!({
        "type":"control_response",
        "response":{
            "subtype":"success",
            "request_id":initialize_id,
            "response":{"commands":[],"agents":[],"output_style":"default","available_output_styles":["default"],"models":[],"account":{},"claude_code_version":"2.1.326"}
        }
    })
}

fn wait_for_file_marker(path: &std::path::Path) {
    for _ in 0..1000 {
        if path.exists() {
            return;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn hold_open_ms() -> u64 {
    env::var("PASEO_FAKE_CLAUDE_HOLD_MS")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(700)
}

fn spawn_stdin_holding_descendant() -> Result<(), String> {
    let executable = env::current_exe().map_err(|error| error.to_string())?;
    Command::new(executable)
        .env("PASEO_FAKE_CLAUDE_SCRIPT", "hold-open")
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn spawn_stdin_eof_helper() -> Result<(), String> {
    let executable = env::current_exe().map_err(|error| error.to_string())?;
    Command::new(executable)
        .env("PASEO_FAKE_CLAUDE_SCRIPT", "stdin-eof-helper")
        .stdin(Stdio::inherit())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn spawn_stdio_holding_descendant() -> Result<(), String> {
    let executable = env::current_exe().map_err(|error| error.to_string())?;
    Command::new(executable)
        .env("PASEO_FAKE_CLAUDE_SCRIPT", "hold-open")
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit())
        .spawn()
        .map_err(|error| error.to_string())?;
    Ok(())
}

fn spawn_version_writer_descendant(script: &str) -> Result<(), String> {
    let executable = env::current_exe().map_err(|error| error.to_string())?;
    let mut command = Command::new(&executable);
    command
        .env("PASEO_FAKE_CLAUDE_SCRIPT", script)
        .stdin(Stdio::null())
        .stdout(Stdio::inherit())
        .stderr(Stdio::inherit());
    if script == "version-cancel-writer" {
        let sync_directory = env::var_os("PASEO_FAKE_CLAUDE_CANCEL_SYNC_DIR")
            .map(PathBuf::from)
            .or_else(|| executable.parent().map(|parent| parent.to_path_buf()))
            .ok_or_else(|| "cancel synchronization directory was not available".to_string())?;
        command.env("PASEO_FAKE_CLAUDE_CANCEL_SYNC_DIR", sync_directory);
    }
    command.spawn().map_err(|error| error.to_string())?;
    Ok(())
}

fn write_file_atomically(path: &std::path::Path, contents: &str) -> Result<(), String> {
    let temporary = path.with_extension("tmp");
    fs::write(&temporary, contents).map_err(|error| error.to_string())?;
    fs::rename(&temporary, path).map_err(|error| error.to_string())
}

fn next_line(input: &mut BufReader<io::StdinLock<'_>>) -> Result<String, String> {
    next_line_optional(input)?.ok_or_else(|| "stdin closed before initialize".to_string())
}

fn next_line_optional(input: &mut BufReader<io::StdinLock<'_>>) -> Result<Option<String>, String> {
    let mut line = String::new();
    match input.read_line(&mut line) {
        Ok(0) => Ok(None),
        Ok(_) => {
            if line.ends_with('\n') {
                line.pop();
                if line.ends_with('\r') {
                    line.pop();
                }
            }
            Ok(Some(line))
        }
        Err(error) => Err(error.to_string()),
    }
}

fn record_stdin(directory: Option<&std::path::Path>, line: &str) -> Result<(), String> {
    let Some(directory) = directory else {
        return Ok(());
    };
    let mut file = OpenOptions::new()
        .append(true)
        .open(directory.join("stdin.jsonl"))
        .map_err(|error| error.to_string())?;
    writeln!(file, "{line}").map_err(|error| error.to_string())
}

fn write_json(path: &std::path::Path, value: &Value) -> Result<(), String> {
    fs::write(
        path,
        serde_json::to_string_pretty(value).map_err(|error| error.to_string())?,
    )
    .map_err(|error| error.to_string())
}

fn recorded_env() -> Value {
    let mut output = BTreeMap::new();
    for (key, value) in env::vars() {
        let upper = key.to_ascii_uppercase();
        let sensitive = ["TOKEN", "KEY", "SECRET", "PASSWORD"]
            .iter()
            .any(|needle| upper.contains(needle));
        if key.starts_with("PASEO_FAKE_CLAUDE") || key == "CLAUDE_AGENT_SDK_VERSION" {
            output.insert(key, Value::String(value));
        } else if sensitive {
            output.insert(key, Value::String("<redacted>".to_string()));
        }
    }
    Value::Object(output.into_iter().collect())
}
