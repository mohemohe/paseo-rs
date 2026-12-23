//! Bounded execution of the external CLIs the daemon reads git and forge state
//! with (`git`, `gh`, `security`, `curl`).
//!
//! Every command runs without a terminal (stdin is closed) in its own process
//! group, and the group is killed once the deadline passes, also when a
//! descendant still holds the output pipes after the command itself exited.
//! So a hung credential helper or network call can never stall a background
//! refresh forever. Output is captured, never logged.

use std::ffi::OsStr;
use std::io;
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use paseo_core::bounded_command::run_bounded_capturing_output;
use paseo_core::workspace_provisioning::ProcessRunner;

/// Apply after command-specific environment overrides so they cannot restore the password.
pub(crate) fn strip_daemon_password(command: &mut Command) {
    command.env_remove("PASEO_PASSWORD");
}

/// The captured result of one finished command.
#[derive(Clone, Debug, Default)]
pub(crate) struct CommandOutput {
    pub(crate) success: bool,
    pub(crate) code: Option<i32>,
    pub(crate) stdout: String,
    pub(crate) stderr: String,
}

/// Runs `program` with `args` in `cwd`, feeding `stdin` when given. A spawn
/// failure (for example a missing executable, `ErrorKind::NotFound`) and a
/// deadline overrun (`ErrorKind::TimedOut`) are errors; a non-zero exit is a
/// normal [`CommandOutput`].
pub(crate) fn run_bounded<S: AsRef<OsStr>>(
    program: &Path,
    args: &[S],
    cwd: &Path,
    envs: &[(&str, &str)],
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<CommandOutput> {
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd);
    for (key, value) in envs {
        command.env(key, value);
    }
    // This runner also launches Claude for one-shot commit messages.
    strip_daemon_password(&mut command);
    let output = run_bounded_capturing_output(&mut command, stdin, timeout).map_err(|error| {
        if error.kind() == io::ErrorKind::TimedOut {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("{} did not finish within {timeout:?}", program.display()),
            )
        } else {
            error
        }
    })?;
    Ok(CommandOutput {
        success: output.status.success(),
        code: output.status.code(),
        stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

/// Runs `program` like [`run_bounded`] (no environment overrides) and returns
/// its raw output.
pub(crate) fn run_bounded_raw(
    program: &str,
    args: &[&str],
    cwd: &Path,
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<Output> {
    let mut command = Command::new(program);
    command.args(args).current_dir(cwd);
    let output = run_bounded_capturing_output(&mut command, stdin, timeout)?;
    Ok(Output {
        status: output.status,
        stdout: output.stdout,
        stderr: output.stderr,
    })
}

/// A [`ProcessRunner`] whose every command must finish within `timeout`, for
/// `GitClient` reads that run in background refreshes.
pub(crate) struct BoundedProcessRunner {
    pub(crate) timeout: Duration,
}

impl ProcessRunner for BoundedProcessRunner {
    fn run(&self, program: &str, args: &[&str], cwd: &Path) -> io::Result<Output> {
        run_bounded_raw(program, args, cwd, None, self.timeout)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn captures_output_and_exit_status() {
        let output = run_bounded(
            Path::new("sh"),
            &["-c", "printf out; printf err >&2; exit 3"],
            Path::new("/"),
            &[],
            None,
            Duration::from_secs(10),
        )
        .expect("sh runs");
        assert!(!output.success);
        assert_eq!(output.code, Some(3));
        assert_eq!(output.stdout, "out");
        assert_eq!(output.stderr, "err");
    }

    #[test]
    fn feeds_stdin() {
        let output = run_bounded(
            Path::new("cat"),
            &[] as &[&str],
            Path::new("/"),
            &[],
            Some(b"hello"),
            Duration::from_secs(10),
        )
        .expect("cat runs");
        assert!(output.success);
        assert_eq!(output.stdout, "hello");
    }

    #[test]
    fn missing_programs_and_deadlines_are_errors() {
        let missing = run_bounded(
            Path::new("/nonexistent/paseo-test-program"),
            &[] as &[&str],
            Path::new("/"),
            &[],
            None,
            Duration::from_secs(1),
        )
        .expect_err("missing program");
        assert_eq!(missing.kind(), io::ErrorKind::NotFound);
        let slow = run_bounded(
            Path::new("sleep"),
            &["5"],
            Path::new("/"),
            &[],
            None,
            Duration::from_millis(100),
        )
        .expect_err("deadline");
        assert_eq!(slow.kind(), io::ErrorKind::TimedOut);
    }

    #[test]
    fn bounded_runner_reports_output_and_deadlines() {
        let runner = BoundedProcessRunner {
            timeout: Duration::from_millis(200),
        };
        let output = runner
            .run("sh", &["-c", "printf out; exit 2"], Path::new("/"))
            .expect("sh runs");
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(output.stdout, b"out");
        let slow = runner
            .run("sleep", &["5"], Path::new("/"))
            .expect_err("deadline");
        assert_eq!(slow.kind(), io::ErrorKind::TimedOut);
    }
}
