use crate::fake_claude;
use paseo_agent::{
    StructuredGenerationError, StructuredGenerationRequest, StructuredGenerationSpec,
    generate_structured, preferred_metadata_model,
};
use serde_json::json;
use std::{fs, time::Duration};
use tempfile::TempDir;

fn request() -> (TempDir, StructuredGenerationRequest) {
    let dir = tempfile::tempdir().unwrap();
    let cwd = dir.path().to_owned();
    let spec = StructuredGenerationSpec {
        executable: fake_claude::find().expect("fake Claude CLI"),
        command_args: vec![],
        env: [
            (
                "PASEO_FAKE_CLAUDE_RECORD_DIR".into(),
                cwd.display().to_string(),
            ),
            ("PASEO_FAKE_CLAUDE_SCRIPT".into(), "stream".into()),
        ]
        .into(),
        cwd,
    };
    (dir,StructuredGenerationRequest {
        spec,model:None,thinking_option_id:None,
        prompt:"Generate a title and a git branch name for a coding agent from the user prompt and attachments.".into(),
        schema_name:"BranchName".into(),
        schema:json!({"type":"object","required":["title","branch"],"properties":{"title":{"type":"string","minLength":1,"maxLength":80},"branch":{"type":"string","minLength":1,"maxLength":100}}}),
        max_retries:2,timeout:Duration::from_secs(10)
    })
}

#[tokio::test]
async fn default_reply_and_internal_flags() {
    let (dir, req) = request();
    assert_eq!(
        generate_structured(req).await.unwrap(),
        json!({"title":"Test workspace","branch":"test-workspace"})
    );
    assert!(!dir.path().join("argv.json").exists());
    assert!(!dir.path().join("stdin.jsonl").exists());
    let args: Vec<String> =
        serde_json::from_slice(&fs::read(dir.path().join("internal/argv.json")).unwrap()).unwrap();
    for flag in [
        "--no-session-persistence",
        "--tools=",
        "--strict-mcp-config",
        "--setting-sources=user",
    ] {
        assert!(args.iter().any(|arg| arg == flag));
    }
    assert!(args.contains(&format!("--model={}", preferred_metadata_model().unwrap())));
    assert!(
        args.iter()
            .any(|arg| arg.contains(r#""disableAllHooks":true"#))
    );
}

#[tokio::test]
async fn override_reply() {
    let (_dir, mut req) = request();
    let expected = json!({"title":"Other","branch":"other"});
    req.spec.env.insert(
        "PASEO_FAKE_CLAUDE_NAMING_REPLY".into(),
        format!("Answer: {expected}"),
    );
    assert_eq!(generate_structured(req).await.unwrap(), expected);
}

#[tokio::test]
async fn exhausts_retries() {
    let (dir, mut req) = request();
    req.spec
        .env
        .insert("PASEO_FAKE_CLAUDE_NAMING_REPLY".into(), "bad json".into());
    assert!(
        matches!(generate_structured(req).await,Err(StructuredGenerationError::InvalidResponse{last_response,validation_errors}) if last_response=="bad json" && validation_errors[0].starts_with("Invalid JSON:"))
    );
    let frames = fs::read_to_string(dir.path().join("internal/stdin.jsonl")).unwrap();
    assert_eq!(frames.matches("You must respond with JSON only").count(), 3);
    assert_eq!(
        frames
            .matches("Previous response was invalid with validation errors:")
            .count(),
        2
    );
    assert_eq!(frames.matches("Invalid JSON:").count(), 2);
}

#[tokio::test]
async fn deadline_covers_retries() {
    let (_dir, mut req) = request();
    req.spec
        .env
        .insert("PASEO_FAKE_CLAUDE_NAMING_REPLY".into(), "{}".into());
    req.spec
        .env
        .insert("PASEO_FAKE_CLAUDE_NAMING_DELAY_MS".into(), "400".into());
    req.timeout = Duration::from_millis(950);
    assert!(matches!(
        generate_structured(req).await,
        Err(StructuredGenerationError::Timeout)
    ));
}
