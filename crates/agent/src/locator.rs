use crate::error::ClaudeError;
use crate::process::spawn_child_serialized;
use crate::stderr::BoundedStderrTail;
use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::Command;

pub const DEFAULT_VERSION_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
const PROBE_OUTPUT_LIMIT: usize = 4096;
const PROBE_DRAIN_POLL: Duration = Duration::from_millis(1);
const PROBE_FAILURE_DRAIN_WAIT: Duration = Duration::from_millis(10);
const PROBE_KILL_REAP_GRACE: Duration = Duration::from_millis(100);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeCliProbe {
    pub executable: PathBuf,
    pub version_output: String,
    pub version: Option<String>,
    pub stderr_tail: String,
}

/// Locates and probes the user-supplied Claude executable or `claude` on PATH.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ClaudeCliLocator {
    configured: Option<PathBuf>,
    probe_timeout: Duration,
}

impl Default for ClaudeCliLocator {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeCliLocator {
    pub fn new() -> Self {
        Self {
            configured: None,
            probe_timeout: DEFAULT_VERSION_PROBE_TIMEOUT,
        }
    }

    pub fn with_executable(path: impl Into<PathBuf>) -> Self {
        Self {
            configured: Some(path.into()),
            probe_timeout: DEFAULT_VERSION_PROBE_TIMEOUT,
        }
    }

    pub fn with_probe_timeout(mut self, timeout: Duration) -> Self {
        self.probe_timeout = timeout;
        self
    }

    pub fn locate(&self) -> Result<PathBuf, ClaudeError> {
        self.locate_with_env(&BTreeMap::new())
    }

    pub fn locate_with_env(&self, env: &BTreeMap<String, String>) -> Result<PathBuf, ClaudeError> {
        self.locate_with_overlay(env, crate::login_shell::overlay())
    }

    #[doc(hidden)]
    pub fn locate_with_overlay(
        &self,
        env: &BTreeMap<String, String>,
        overlay: Option<&std::collections::HashMap<String, String>>,
    ) -> Result<PathBuf, ClaudeError> {
        let program = self.configured.as_deref().unwrap_or(Path::new("claude"));
        let windows = cfg!(windows);
        let lookup = |key: &str| lookup_env(env, overlay, key, windows);
        let pathext = lookup("PATHEXT");
        let candidates = |base: &Path| executable_candidates(base, pathext.as_deref(), windows);
        let found = if looks_like_path(program) {
            candidates(program)
                .into_iter()
                .find(|path| executable_file(path))
        } else {
            let in_path = lookup("PATH").and_then(|paths| {
                std::env::split_paths(&paths)
                    .flat_map(|dir| candidates(&dir.join(program)))
                    .find(|path| executable_file(path))
            });
            in_path.or_else(|| {
                // The native Windows installer puts `claude.exe` in
                // `%USERPROFILE%\.local\bin`, which a daemon started outside
                // the user's shell may not have on PATH.
                let home = lookup(if windows { "USERPROFILE" } else { "HOME" })
                    .filter(|home| !home.is_empty())
                    .map(PathBuf::from)
                    .or_else(std::env::home_dir)?;
                default_install_candidates(program, &home, windows)
                    .into_iter()
                    .flat_map(|path| candidates(&path))
                    .find(|path| executable_file(path))
            })
        };
        found.ok_or_else(|| ClaudeError::ExecutableNotFound {
            program: program.display().to_string(),
        })
    }

    pub async fn probe_version(&self) -> Result<ClaudeCliProbe, ClaudeError> {
        self.probe_version_with(&[], &BTreeMap::new()).await
    }

    pub async fn probe_version_with(
        &self,
        args: &[String],
        env: &BTreeMap<String, String>,
    ) -> Result<ClaudeCliProbe, ClaudeError> {
        let executable = self.locate_with_env(env)?;
        probe_with_launch(&executable, self.probe_timeout, args, env).await
    }
}

fn looks_like_path(path: &Path) -> bool {
    path.is_absolute() || path.components().count() > 1
}

const DEFAULT_PATHEXT: &str = ".COM;.EXE;.BAT;.CMD";

/// Launch env first, then the login-shell overlay, then the process env.
/// Windows env names are case-insensitive (`Path` is the usual spelling).
pub(crate) fn lookup_env(
    env: &BTreeMap<String, String>,
    overlay: Option<&std::collections::HashMap<String, String>>,
    key: &str,
    windows: bool,
) -> Option<OsString> {
    let matches = |name: &String| {
        if windows {
            name.eq_ignore_ascii_case(key)
        } else {
            name == key
        }
    };
    env.iter()
        .find(|(name, _)| matches(name))
        .or_else(|| overlay?.iter().find(|(name, _)| matches(name)))
        .map(|(_, value)| OsString::from(value))
        .or_else(|| std::env::var_os(key))
}

/// Mirrors node-which: on Windows a name without an extension only matches
/// with one of PATHEXT's extensions; a name with an extension is tried as-is first.
pub(crate) fn executable_candidates(
    base: &Path,
    pathext: Option<&OsStr>,
    windows: bool,
) -> Vec<PathBuf> {
    if !windows {
        return vec![base.to_path_buf()];
    }
    let pathext = pathext
        .and_then(OsStr::to_str)
        .filter(|value| !value.trim().is_empty())
        .unwrap_or(DEFAULT_PATHEXT);
    let mut candidates = Vec::new();
    if base.extension().is_some() {
        candidates.push(base.to_path_buf());
    }
    candidates.extend(
        pathext
            .split(';')
            .map(str::trim)
            .filter(|ext| !ext.is_empty())
            .map(|ext| {
                let mut name = base.as_os_str().to_owned();
                name.push(ext);
                PathBuf::from(name)
            }),
    );
    candidates
}

/// Default native-installer location, consulted only for the default `claude` name.
fn default_install_candidates(program: &Path, home: &Path, windows: bool) -> Vec<PathBuf> {
    if !windows || program != Path::new("claude") {
        return Vec::new();
    }
    vec![home.join(".local").join("bin").join("claude")]
}

pub(crate) fn executable_file(path: &Path) -> bool {
    let Ok(metadata) = std::fs::metadata(path) else {
        return false;
    };
    if !metadata.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        metadata.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

#[derive(Default)]
struct ProbePipeCapture {
    bytes: Mutex<Vec<u8>>,
}

impl ProbePipeCapture {
    fn push_bytes(&self, bytes: &[u8], limit: usize) {
        let mut output = self
            .bytes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let remaining = limit.saturating_sub(output.len());
        if remaining > 0 {
            output.extend_from_slice(&bytes[..bytes.len().min(remaining)]);
        }
    }

    fn bytes(&self) -> Vec<u8> {
        self.bytes
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

pub async fn probe_executable_version(
    executable: &Path,
    timeout: Duration,
) -> Result<ClaudeCliProbe, ClaudeError> {
    probe_with_launch(executable, timeout, &[], &BTreeMap::new()).await
}

async fn probe_with_launch(
    executable: &Path,
    timeout: Duration,
    args: &[String],
    env: &BTreeMap<String, String>,
) -> Result<ClaudeCliProbe, ClaudeError> {
    let program = executable.display().to_string();
    let mut command = Command::new(executable);
    command
        .args(args)
        .arg("--version")
        .envs(crate::login_shell::child_env())
        .envs(env)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let mut child =
        spawn_child_serialized(&mut command).map_err(|error| ClaudeError::SpawnFailed {
            program: program.clone(),
            kind: error.kind(),
            message: error.to_string(),
        })?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| ClaudeError::VersionProbeFailed {
            program: program.clone(),
            message: "stdout pipe was not available".to_string(),
            stderr_tail: String::new(),
        })?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| ClaudeError::VersionProbeFailed {
            program: program.clone(),
            message: "stderr pipe was not available".to_string(),
            stderr_tail: String::new(),
        })?;
    let stdout_capture = Arc::new(ProbePipeCapture::default());
    let stderr_capture = Arc::new(ProbePipeCapture::default());
    let stdout_reader = read_bounded_capture(stdout, PROBE_OUTPUT_LIMIT, stdout_capture.clone());
    let stderr_reader = read_bounded_capture(stderr, PROBE_OUTPUT_LIMIT, stderr_capture.clone());
    tokio::pin!(stdout_reader);
    tokio::pin!(stderr_reader);

    let deadline = tokio::time::Instant::now() + timeout;
    let deadline_sleep = tokio::time::sleep_until(deadline);
    tokio::pin!(deadline_sleep);
    let mut wait_result: Option<std::io::Result<std::process::ExitStatus>> = None;
    let mut stdout_read = None;
    let mut stderr_read = None;
    let mut expired = false;
    let mut failure_drain_deadline = None;
    loop {
        if matches!(&wait_result, Some(Err(_))) {
            break;
        }
        if matches!(&wait_result, Some(Ok(status)) if !status.success()) {
            let drain_deadline = failure_drain_deadline
                .get_or_insert_with(|| tokio::time::Instant::now() + PROBE_FAILURE_DRAIN_WAIT);
            if stderr_read.is_some() || tokio::time::Instant::now() >= *drain_deadline {
                break;
            }
        } else if expired {
            break;
        } else if wait_result.is_some() {
            if stdout_read.is_some() && stderr_read.is_some() {
                break;
            }
            if reported_version(&stdout_capture.bytes(), &stderr_capture.bytes()).is_some()
                || matches!(&stdout_read, Some(Err(_)))
                || matches!(&stderr_read, Some(Err(_)))
            {
                break;
            }
        }
        tokio::select! {
            biased;
            status = child.wait(), if wait_result.is_none() => {
                wait_result = Some(status);
            }
            read = &mut stdout_reader, if stdout_read.is_none() => {
                stdout_read = Some(read);
            }
            read = &mut stderr_reader, if stderr_read.is_none() => {
                stderr_read = Some(read);
            }
            _ = tokio::time::sleep(PROBE_DRAIN_POLL), if wait_result.is_some() => {},
            _ = &mut deadline_sleep, if !expired => {
                expired = true;
                // Exit notification can lag the OS status. Give a late failure
                // the same bounded stderr drain as a normally observed exit.
                if wait_result.is_none() {
                    wait_result = child.try_wait().transpose();
                }
            }
        }
    }

    let Some(wait_result) = wait_result else {
        let _ = child.start_kill();
        let _ = tokio::time::timeout(PROBE_KILL_REAP_GRACE, child.wait()).await;
        return Err(ClaudeError::VersionProbeTimeout {
            program,
            timeout_ms: timeout.as_millis() as u64,
        });
    };
    let wait_result = match wait_result {
        Ok(status) => status,
        Err(error) => return Err(ClaudeError::io("wait for Claude version probe", error)),
    };
    if let Some(Err(error)) = stdout_read {
        return Err(ClaudeError::io("read Claude version probe output", error));
    }
    if let Some(Err(error)) = stderr_read {
        return Err(ClaudeError::io("read Claude version probe output", error));
    }
    let stdout_bytes = stdout_capture.bytes();
    let stderr_bytes = stderr_capture.bytes();
    let stderr_tail = BoundedStderrTail::from_bytes(&stderr_bytes);
    if !wait_result.success() {
        return Err(ClaudeError::VersionProbeFailed {
            program,
            message: format!("`--version` exited with {wait_result}"),
            stderr_tail,
        });
    }
    let version = reported_version(&stdout_bytes, &stderr_bytes);
    let version_output = String::from_utf8_lossy(&stdout_bytes).trim().to_string();
    Ok(ClaudeCliProbe {
        executable: executable.to_path_buf(),
        version,
        version_output,
        stderr_tail,
    })
}

// Upstream parseReportedClaudeVersion guards the manifest parser's bare-version fallback.
fn reported_version(stdout: &[u8], stderr: &[u8]) -> Option<String> {
    let output = format!(
        "{}\n{}",
        String::from_utf8_lossy(stdout),
        String::from_utf8_lossy(stderr)
    );
    let identified = output
        .to_ascii_lowercase()
        .match_indices("(claude code)")
        .any(|(index, _)| {
            let prefix = &output[..index];
            let trimmed = prefix.trim_end();
            if trimmed.len() == prefix.len() {
                return false;
            }
            let mut parts = trimmed.rsplit('.');
            let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
            parts.next().is_some_and(digits)
                && parts.next().is_some_and(digits)
                && parts
                    .next()
                    .is_some_and(|part| part.ends_with(|c: char| c.is_ascii_digit()))
        });
    if !identified {
        return None;
    }
    let [major, minor, patch] = crate::parse_claude_code_version(&output)?;
    Some(format!("{major}.{minor}.{patch}"))
}

async fn read_bounded_capture<R>(
    mut reader: R,
    limit: usize,
    capture: Arc<ProbePipeCapture>,
) -> std::io::Result<()>
where
    R: AsyncRead + Unpin,
{
    let mut buffer = [0_u8; 4096];
    loop {
        let read = reader.read(&mut buffer).await?;
        if read == 0 {
            return Ok(());
        }
        capture.push_bytes(&buffer[..read], limit);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_identified_versions_count() {
        assert_eq!(
            reported_version(b"wrapper 9.8.7\n02.1.283 (Claude Code)", b"").as_deref(),
            Some("2.1.283")
        );
        assert_eq!(
            reported_version(b"9.8.7", b"2.1.284  (claude code)").as_deref(),
            Some("2.1.284")
        );
        assert_eq!(
            reported_version(b"wrapper 1.2.3", b"unknown (Claude Code)"),
            None
        );
        assert_eq!(reported_version(b"", b""), None);
    }

    #[test]
    fn windows_candidates_follow_pathext() {
        let base = Path::new(r"C:\bin\claude");
        assert_eq!(
            executable_candidates(base, Some(OsStr::new(".EXE;.CMD")), true),
            [
                PathBuf::from(r"C:\bin\claude.EXE"),
                PathBuf::from(r"C:\bin\claude.CMD")
            ]
        );
        assert_eq!(
            executable_candidates(base, None, true).len(),
            DEFAULT_PATHEXT.split(';').count()
        );
        assert_eq!(
            executable_candidates(Path::new("claude.exe"), Some(OsStr::new(".EXE")), true)[0],
            PathBuf::from("claude.exe")
        );
        assert_eq!(
            executable_candidates(base, None, false),
            [base.to_path_buf()]
        );
    }

    #[test]
    fn windows_env_lookup_ignores_key_case() {
        let env = BTreeMap::from([("Path".into(), "launch".into())]);
        assert_eq!(
            lookup_env(&env, None, "PATH", true),
            Some(OsString::from("launch"))
        );
        let overlay =
            std::collections::HashMap::from([("pathext".to_string(), ".EXE".to_string())]);
        assert_eq!(
            lookup_env(&BTreeMap::new(), Some(&overlay), "PATHEXT", true),
            Some(OsString::from(".EXE"))
        );
        assert_ne!(
            lookup_env(&env, None, "PATH", false),
            Some(OsString::from("launch"))
        );
    }

    #[test]
    fn windows_default_install_dir_only_for_default_name() {
        let home = Path::new(r"C:\Users\me");
        assert_eq!(
            default_install_candidates(Path::new("claude"), home, true),
            [home.join(".local").join("bin").join("claude")]
        );
        assert!(default_install_candidates(Path::new("wrapper"), home, true).is_empty());
        assert!(default_install_candidates(Path::new("claude"), home, false).is_empty());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn wrapper_probe_accepts_stderr_while_helper_holds_pipes() {
        let args = [
            "-c",
            r#"[ "$1" = --version ] && [ "$PROBE" = ok ] || exit 1
echo 'wrapper 1.0.0'
sleep 3 &
echo '2.1.326 (Claude Code)' >&2"#,
            "wrapper",
        ]
        .map(String::from);
        let probe = tokio::time::timeout(
            Duration::from_secs(2),
            ClaudeCliLocator::with_executable("/bin/sh")
                .probe_version_with(&args, &BTreeMap::from([("PROBE".into(), "ok".into())])),
        )
        .await
        .expect("probe waited for helper EOF")
        .unwrap();
        assert_eq!(probe.version.as_deref(), Some("2.1.326"));
    }
}
