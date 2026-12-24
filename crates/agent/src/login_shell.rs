//! Desktop-only login-shell snapshot. Keep it separate from persisted launch options.
use std::{
    collections::HashMap,
    ffi::OsString,
    path::PathBuf,
    process::Stdio,
    sync::OnceLock,
    time::{Duration, Instant},
};
use tokio::{io::AsyncReadExt, process::Command, time::timeout};

type Env = HashMap<String, String>;
static OVERLAY: OnceLock<Env> = OnceLock::new();

pub fn install_overlay(map: Env) {
    let _ = OVERLAY.set(map);
}

pub fn overlay() -> Option<&'static Env> {
    OVERLAY.get()
}

pub fn var(name: &str) -> Option<OsString> {
    var_with_overlay(name, overlay())
}

fn var_with_overlay(name: &str, shell: Option<&Env>) -> Option<OsString> {
    shell
        .and_then(|map| map.get(name))
        .map(OsString::from)
        .or_else(|| std::env::var_os(name))
}

/// Launch overrides are already merged over provider overrides by the caller.
pub fn claude_config_dir(
    env: &std::collections::BTreeMap<String, String>,
) -> std::io::Result<PathBuf> {
    resolve_config_dir(env, overlay())
}

fn resolve_config_dir(
    env: &std::collections::BTreeMap<String, String>,
    shell: Option<&Env>,
) -> std::io::Result<PathBuf> {
    let lookup = |key: &str| {
        env.get(key)
            .map(OsString::from)
            .or_else(|| var_with_overlay(key, shell))
            .map(PathBuf::from)
    };
    lookup("CLAUDE_CONFIG_DIR")
        .or_else(|| {
            lookup("HOME")
                .filter(|home| !home.as_os_str().is_empty())
                .or_else(std::env::home_dir)
                .map(|home| home.join(".claude"))
        })
        .ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                "Cannot resolve Claude config directory",
            )
        })
}

#[test]
fn claude_project_dir_uses_process_cwd_for_relative_config() {
    let env = std::collections::BTreeMap::from([("CLAUDE_CONFIG_DIR".into(), "relative".into())]);
    let root = claude_config_dir(&env).unwrap();
    assert!(root.is_relative());
    let project =
        crate::persisted_sessions::claude_project_dir(&root, std::path::Path::new("/workspace"));
    assert_eq!(
        std::path::absolute(project.parent().unwrap()).unwrap(),
        std::env::current_dir().unwrap().join("relative/projects")
    );
}

#[test]
fn config_dir_uses_shell_before_inherited_and_after_overrides() {
    let key = "CLAUDE_CONFIG_DIR".to_owned();
    let shell = Env::from([(key.clone(), "/shell".into())]);
    let mut env = std::collections::BTreeMap::from([("HOME".into(), "/home".into())]);
    assert_eq!(
        resolve_config_dir(&env, Some(&shell)).unwrap(),
        PathBuf::from("/shell")
    );
    env.insert(key, "/override".into());
    assert_eq!(
        resolve_config_dir(&env, Some(&shell)).unwrap(),
        PathBuf::from("/override")
    );
}

/// Apply before provider and per-launch overrides.
pub fn child_env() -> impl Iterator<Item = (&'static str, &'static str)> {
    overlay()
        .into_iter()
        .flatten()
        .map(|(k, v)| (k.as_str(), v.as_str()))
}

/// The whole environment a child launched with `overrides` sees, so without the daemon's
/// password.
pub fn launch_env(
    overrides: std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    launch_env_without(&[], overrides)
}

/// The same without the variables of the daemon that `unset` names.
pub fn launch_env_without(
    unset: &[String],
    overrides: std::collections::BTreeMap<String, String>,
) -> std::collections::BTreeMap<String, String> {
    current_env()
        .into_iter()
        .chain(child_env().map(|(k, v)| (k.to_owned(), v.to_owned())))
        .filter(|(key, _)| !unset.contains(key))
        .chain(overrides)
        .filter(|(key, _)| key != "PASEO_PASSWORD")
        .collect()
}

fn current_env() -> Env {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

pub fn print_env_dump(marker: &str) {
    if let Ok(json) = serde_json::to_string(&current_env()) {
        println!("{marker}{json}{marker}");
    }
}

pub struct ResolveOptions {
    pub shell: Option<PathBuf>,
    pub base_env: Env,
    pub timeout_ms: u64,
    pub dump_command: Vec<String>,
}

impl ResolveOptions {
    pub fn inherited(dump_command: Vec<String>) -> Self {
        let base_env = current_env();
        let timeout_ms = base_env
            .get("PASEO_SHELL_ENV_TIMEOUT_MS")
            .and_then(|s| s.parse().ok())
            .filter(|ms| *ms > 0)
            .unwrap_or(30_000);
        Self {
            shell: None,
            base_env,
            timeout_ms,
            dump_command,
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum LoginShellError {
    Unsupported,
    Process,
    Timeout,
    InvalidDump,
}

async fn capture(
    command: &mut Command,
    env: &Env,
    budget: Duration,
) -> Result<Vec<u8>, LoginShellError> {
    use LoginShellError::*;
    if budget.is_zero() {
        return Err(Timeout);
    }
    let mut child = crate::process::configure_background_command(command)
        .env_clear()
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .map_err(|_| Process)?;
    let mut stdout = child.stdout.take().ok_or(Process)?.take(8 * 1024 * 1024);
    let mut bytes = Vec::new();
    let result = timeout(budget, async {
        stdout.read_to_end(&mut bytes).await?;
        child.wait().await
    })
    .await;
    match result {
        Ok(Ok(status)) if status.success() => Ok(bytes),
        Ok(Ok(_)) => Err(Process),
        other => {
            let _ = child.kill().await;
            Err(if other.is_err() { Timeout } else { Process })
        }
    }
}

async fn account_shell(env: &Env, budget: Duration) -> Option<PathBuf> {
    let user = env
        .get("USER")
        .or_else(|| env.get("LOGNAME"))
        .filter(|s| !s.is_empty())?;
    let mut command = if cfg!(target_os = "macos") {
        let mut cmd = Command::new("/usr/bin/dscl");
        cmd.args([".", "-read", &format!("/Users/{user}"), "UserShell"]);
        cmd
    } else {
        let mut cmd = Command::new("/usr/bin/getent");
        cmd.args(["passwd", user]);
        cmd
    };
    let bytes = capture(&mut command, env, budget).await.ok()?;
    let path = std::str::from_utf8(&bytes)
        .ok()?
        .trim()
        .rsplit(':')
        .next()?
        .trim();
    (path.starts_with('/') && path != "/bin/false").then(|| path.into())
}

pub async fn resolve(mut options: ResolveOptions) -> Result<Env, LoginShellError> {
    let start = Instant::now();
    let total = Duration::from_millis(options.timeout_ms);
    let remaining = || total.saturating_sub(start.elapsed());
    let env = &mut options.base_env;
    for key in [
        "PASEO_NODE_ENV",
        "PASEO_DESKTOP_MANAGED",
        "PASEO_SUPERVISED",
    ] {
        env.remove(key);
    }
    let shell = match options.shell.or_else(|| {
        env.get("SHELL")
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    }) {
        Some(shell) => shell,
        None => account_shell(env, remaining()).await.unwrap_or_else(|| {
            if cfg!(target_os = "macos") {
                "/bin/zsh"
            } else {
                "/bin/bash"
            }
            .into()
        }),
    };
    let name = shell
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or_default();
    let csh = matches!(name, "csh" | "tcsh");
    if matches!(
        name,
        "nu" | "xonsh" | "powershell" | "powershell-preview" | "pwsh" | "pwsh-preview"
    ) {
        return Err(LoginShellError::Unsupported);
    }
    let marker = uuid::Uuid::new_v4().simple().to_string();
    let marker = &marker[..12];
    if options.dump_command.is_empty() {
        return Err(LoginShellError::InvalidDump);
    }
    let script = options
        .dump_command
        .iter()
        .map(String::as_str)
        .chain([marker])
        .map(|s| format!("'{}'", s.replace('\'', "'\\''")))
        .collect::<Vec<_>>()
        .join(" ");
    let mut error = LoginShellError::Timeout;
    for interactive in [true, false] {
        let mut cmd = Command::new(&shell);
        if csh {
            #[cfg(unix)]
            if !interactive {
                cmd.arg0(format!("-{name}"));
            }
            cmd.arg(if interactive { "-ic" } else { "-c" });
        } else {
            if interactive {
                cmd.arg("-i");
            }
            cmd.args(["-l", "-c"]);
        }
        let budget = if interactive {
            Duration::from_millis((options.timeout_ms / 2).max(1)).min(remaining())
        } else {
            remaining()
        };
        match capture(cmd.arg(&script), env, budget)
            .await
            .and_then(|bytes| parse_dump(&bytes, marker))
        {
            Ok(map) => return Ok(map),
            Err(err) => error = err,
        }
    }
    Err(error)
}

fn parse_dump(bytes: &[u8], marker: &str) -> Result<Env, LoginShellError> {
    let output = String::from_utf8_lossy(bytes);
    let (body, _) = output
        .rsplit_once(marker)
        .ok_or(LoginShellError::InvalidDump)?;
    for json in body.split(marker).skip(1) {
        if let Ok(mut map) = serde_json::from_str::<Env>(json) {
            map.remove("XDG_RUNTIME_DIR");
            return Ok(map);
        }
    }
    Err(LoginShellError::InvalidDump)
}
