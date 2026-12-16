use crate::fake_claude;
use paseo_agent::{ClaudeCliLauncher, ClaudeError, discover_claude_models};
use serde_json::Value;
use std::{collections::BTreeMap, fs};

fn launcher() -> ClaudeCliLauncher {
    ClaudeCliLauncher::new(fake_claude::find().expect("fake Claude"))
}

#[tokio::test]
async fn discovery_only_initializes_and_normalizes_advertised_models() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let path = home.display().to_string();
    let env = BTreeMap::from([
        ("HOME".into(), path.clone()),
        ("PASEO_FAKE_CLAUDE_RECORD_DIR".into(), path.clone()),
        ("PASEO_FAKE_CLAUDE_MYTHOS".into(), "1".into()),
    ]);
    let models = discover_claude_models(&launcher(), &["--fake-wrapper".into()], &env)
        .await
        .unwrap();
    assert_eq!(
        models.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
        ["claude-mythos-5-2", "claude-sonnet-4-6"]
    );
    assert_eq!(
        fs::read_to_string(home.join("internal/cwd.txt")).unwrap(),
        path
    );
    let args: Vec<String> =
        serde_json::from_slice(&fs::read(home.join("internal/argv.json")).unwrap()).unwrap();
    assert_eq!(args[0], "--fake-wrapper");
    for flag in [
        "--tools=",
        "--strict-mcp-config",
        "--setting-sources=user",
        "--no-session-persistence",
    ] {
        assert!(args.iter().any(|arg| arg == flag), "{args:?}");
    }
    assert!(
        args.windows(2)
            .any(|pair| pair == ["--settings", r#"{"disableAllHooks":true}"#])
    );
    let input = fs::read_to_string(home.join("internal/stdin.jsonl")).unwrap();
    let frame: Value = serde_json::from_str(&input).unwrap();
    assert_eq!(frame["request"]["subtype"], "initialize");
}

#[tokio::test]
async fn discovery_rejects_failed_or_silent_initialize() {
    let dir = tempfile::tempdir().unwrap();
    let mut env = BTreeMap::from([
        ("HOME".into(), dir.path().display().to_string()),
        ("PASEO_FAKE_CLAUDE_SCRIPT".into(), "initialize-error".into()),
        ("PASEO_FAKE_CLAUDE_HOLD_MS".into(), "6000".into()),
    ]);
    assert!(matches!(
        discover_claude_models(&launcher(), &[], &env).await,
        Err(ClaudeError::Control(_))
    ));
    env.insert(
        "PASEO_FAKE_CLAUDE_SCRIPT".into(),
        "initialize-silent".into(),
    );
    assert!(matches!(
        discover_claude_models(&launcher(), &[], &env).await,
        Err(ClaudeError::InitializeTimeout { .. })
    ));
}
