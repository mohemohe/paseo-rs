use crate::fake_claude;
use serde_json::Value;
use std::io::Write;
use std::process::{Command, Output, Stdio};

// Paseo 0.20.3 SDK frames, with volatile IDs, HTTP credentials and prompt prose removed.
const MCP: &str = r#"{"request_id":"init","type":"control_request","request":{"subtype":"initialize","hooks":{"PreToolUse":[{"hookCallbackIds":["hook_0"]}],"PostToolUse":[{"hookCallbackIds":["hook_1"]}],"SubagentStop":[{"hookCallbackIds":["hook_2"]}],"Stop":[{"hookCallbackIds":["hook_3"]}]},"appendSystemPrompt":"","forwardSubagentText":true,"perTaskStopAffordance":true,"mcpServers":{"paseo":{"type":"http","url":"http://127.0.0.1:1/mcp/agents"}}}}"#;
const INIT: &str = r#"{"request_id":"probe","type":"control_request","request":{"subtype":"initialize","systemPrompt":[""]}}"#;
const BRANCH: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"Generate a title and a git branch name for a coding agent from the user prompt and attachments.\n\nYou must respond with JSON only that matches this JSON Schema:\n{\"type\":\"object\",\"properties\":{\"title\":{\"type\":\"string\",\"minLength\":1,\"maxLength\":80},\"branch\":{\"type\":\"string\",\"minLength\":1,\"maxLength\":100}},\"required\":[\"title\",\"branch\"],\"title\":\"BranchName\"}"}]},"parent_tool_use_id":null,"uuid":"one","session_id":""}"#;
const USER: &str = r#"{"type":"user","message":{"role":"user","content":[{"type":"text","text":"hello capture"}]},"parent_tool_use_id":null,"uuid":"two","session_id":""}"#;
const DISCOVERY: &[&str] = &[
    "--tools=",
    "--setting-sources=user",
    "--strict-mcp-config",
    "--no-session-persistence",
    "--settings",
    r#"{"disableAllHooks":true}"#,
];
const STDIO: &[&str] = &["--permission-prompt-tool=stdio"];

fn run(dir: &std::path::Path, flags: &[&str], input: &[&str]) -> Output {
    run_script(dir, "stream", flags, input)
}

fn run_script(dir: &std::path::Path, script: &str, flags: &[&str], input: &[&str]) -> Output {
    let mut child = Command::new(fake_claude::find().expect("build fake Claude"))
        .args([
            "--output-format",
            "stream-json",
            "--verbose",
            "--input-format",
            "stream-json",
        ])
        .args(flags)
        .env("PASEO_FAKE_CLAUDE_SCRIPT", script)
        .env("PASEO_FAKE_CLAUDE_RECORD_DIR", dir)
        .env("PASEO_FAKE_CLAUDE_MYTHOS", "1")
        .env("PASEO_FAKE_CLAUDE_REPLY", "configured")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    if !input.is_empty() {
        writeln!(child.stdin.take().unwrap(), "{}", input.join("\n")).unwrap();
    }
    child.wait_with_output().unwrap()
}

fn frames(output: Output) -> Vec<Value> {
    assert!(output.status.success(), "{output:?}");
    String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

#[test]
fn mcp_initialize_and_workspace_reply_are_scoped() {
    let dir = tempfile::tempdir().unwrap();
    let replies = frames(run(
        dir.path(),
        &[STDIO[0], "--no-session-persistence"],
        &[MCP, BRANCH, USER],
    ));
    assert_eq!(replies[0]["response"]["request_id"], "init");
    assert_eq!(
        replies[0]["response"]["response"]["mcp_servers_applied"],
        true
    );
    let texts: Vec<_> = replies
        .iter()
        .filter(|f| f["type"] == "assistant")
        .filter_map(|f| f["message"]["content"][0]["text"].as_str())
        .collect();
    assert_eq!(
        texts,
        [
            r#"{"title":"Test workspace","branch":"test-workspace"}"#,
            "configured"
        ]
    );
}

#[test]
fn interrupt_answers_nonpersistent_naming_request() {
    let dir = tempfile::tempdir().unwrap();
    let replies = frames(run_script(
        dir.path(),
        "interrupt",
        &[STDIO[0], "--no-session-persistence"],
        &[MCP, BRANCH],
    ));
    let assistant = replies.iter().find(|f| f["type"] == "assistant").unwrap();
    assert_eq!(
        assistant["message"]["content"][0]["text"],
        r#"{"title":"Test workspace","branch":"test-workspace"}"#
    );
    assert!(
        replies
            .iter()
            .any(|f| f["type"] == "result" && f["is_error"] == false)
    );
}

#[test]
fn interactive_quoted_naming_prompt_waits_for_interrupt() {
    let dir = tempfile::tempdir().unwrap();
    let interrupt =
        r#"{"type":"control_request","request_id":"stop","request":{"subtype":"interrupt"}}"#;
    let replies = frames(run_script(
        dir.path(),
        "interrupt",
        STDIO,
        &[MCP, BRANCH, interrupt],
    ));
    assert!(!replies.iter().any(|f| f["type"] == "assistant"));
    let result = replies.iter().find(|f| f["type"] == "result").unwrap();
    assert_eq!(result["user_message_uuid"], "one");
    assert_eq!(result["errors"][0], "interrupted");
}

#[test]
fn ordinary_launch_keeps_configured_reply_for_quoted_naming_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let replies = frames(run(dir.path(), STDIO, &[MCP, BRANCH]));
    let assistant = replies.iter().find(|f| f["type"] == "assistant").unwrap();
    assert_eq!(assistant["message"]["content"][0]["text"], "configured");
}

#[test]
fn discovery_preserves_interactive_recordings() {
    let dir = tempfile::tempdir().unwrap();
    let dir = dir.path();
    let normal = frames(run(dir, STDIO, &[INIT, USER]));
    assert!(
        normal[0]["response"]["response"]
            .get("mcp_servers_applied")
            .is_none()
    );
    let recordings =
        || ["argv.json", "stdin.jsonl"].map(|name| std::fs::read(dir.join(name)).unwrap());
    let before = recordings();
    let replies = frames(run(dir, DISCOVERY, &[INIT]));
    assert_eq!(replies[0]["response"]["subtype"], "success");
    assert_eq!(
        replies[0]["response"]["response"]["models"][0]["resolvedModel"],
        "claude-mythos-5-2"
    );
    assert_eq!(recordings(), before);
    assert_eq!(
        std::fs::read_to_string(dir.join("internal/discoveries.log"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    for flags in [&[][..], &DISCOVERY[1..]] {
        let rejected = run(dir, flags, &[]);
        assert!(!rejected.status.success());
        assert!(
            String::from_utf8_lossy(&rejected.stderr)
                .contains("missing --permission-prompt-tool=stdio")
        );
    }
}
