#![cfg(unix)]
use paseo_agent::{
    ClaudeCliLocator,
    login_shell::{LoginShellError, ResolveOptions, resolve},
};
use std::{
    collections::HashMap,
    fs,
    os::unix::fs::PermissionsExt,
    path::Path,
    time::{Duration, Instant},
};

fn script(path: &Path, body: &str) {
    fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

fn options(dir: &Path, body: &str) -> ResolveOptions {
    let shell = dir.join("shell");
    script(&shell, body);
    let dump = dir.join("dump 'env");
    script(
        &dump,
        r#"test "$1" = "arg 'quoted" || exit 1
test "$#" = 2 && test "${#2}" = 12 || exit 2
printf '%s{"KEY":"one\\ntwo","XDG_RUNTIME_DIR":"ignored"}%s\n' "$2" "$2""#,
    );
    ResolveOptions {
        shell: Some(shell),
        base_env: HashMap::from([("PASEO_SUPERVISED".into(), "1".into())]),
        timeout_ms: 2000,
        dump_command: vec![dump.display().to_string(), "arg 'quoted".into()],
    }
}

#[tokio::test]
async fn noisy_multiline_dump() {
    let dir = tempfile::tempdir().unwrap();
    let opts = options(
        dir.path(),
        r#"test "$1 $2 $3" = "-i -l -c" && test -z "$PASEO_SUPERVISED" || exit 1
echo startup
eval "$4" || exit 2
echo logout"#,
    );
    assert_eq!(
        resolve(opts).await.unwrap(),
        HashMap::from([("KEY".into(), "one\ntwo".into())])
    );
}

#[tokio::test]
async fn retry_noninteractive() {
    let dir = tempfile::tempdir().unwrap();
    let opts = options(
        dir.path(),
        r#"if test "$1" = "-i"; then echo tried > "$0.tried"; exit 1; fi
test -f "$0.tried" && test "$1 $2" = "-l -c" && eval "$3""#,
    );
    assert!(resolve(opts).await.is_ok());
}

#[tokio::test]
async fn timeout_is_shared() {
    let dir = tempfile::tempdir().unwrap();
    let mut opts = options(dir.path(), "exec /bin/sleep 5");
    opts.timeout_ms = 200;
    let start = Instant::now();
    assert_eq!(resolve(opts).await, Err(LoginShellError::Timeout));
    assert!(start.elapsed() < Duration::from_millis(1000));
}

#[tokio::test]
async fn missing_markers() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(
        resolve(options(dir.path(), "echo '{}'")).await,
        Err(LoginShellError::InvalidDump)
    );
}

#[test]
fn locator_precedence() {
    let dir = tempfile::tempdir().unwrap();
    let claude = dir.path().join("claude");
    let configured = dir.path().join("configured");
    script(&claude, "exit 0");
    script(&configured, "exit 0");
    let env = HashMap::from([("PATH".into(), dir.path().display().to_string())]);
    let mut overrides = std::collections::BTreeMap::new();
    assert_eq!(
        ClaudeCliLocator::new()
            .locate_with_overlay(&overrides, Some(&env))
            .unwrap(),
        claude
    );
    overrides.insert(
        "PATH".into(),
        dir.path().join("empty").display().to_string(),
    );
    assert!(
        ClaudeCliLocator::new()
            .locate_with_overlay(&overrides, Some(&env))
            .is_err()
    );
    assert_eq!(
        ClaudeCliLocator::with_executable(&configured)
            .locate_with_overlay(&overrides, Some(&env))
            .unwrap(),
        configured
    );
}

#[tokio::test]
async fn retries_invalid_json_and_timeout() {
    for first in [
        r#"eval "$4" | /usr/bin/sed 's/{.*}/{bad}/'"#,
        "exec /bin/sleep 5",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut opts = options(
            dir.path(),
            &format!(
                r#"if test "$1" = "-i"; then
    {first}
else
    eval "$3"
fi"#
            ),
        );
        opts.timeout_ms = 1000;
        assert_eq!(resolve(opts).await.unwrap()["KEY"], "one\ntwo");
    }
}
