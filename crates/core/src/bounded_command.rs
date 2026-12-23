//! A command whose whole run, including draining its output, is bounded by
//! one deadline.
//!
//! The command runs in its own process group. Its exit is observed without
//! reaping it (`WNOWAIT`), so its pid, which is also the group id, cannot be
//! reused before the group is killed. A descendant that keeps stdout or stderr
//! open after the command exited (a credential helper, an SSH control master)
//! therefore cannot hold the caller past the deadline either: the group is
//! killed, the call reports `TimedOut`, and a reader thread still blocked on a
//! pipe some other process holds stays detached.

use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::process::{Command, ExitStatus, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

#[cfg(unix)]
use rustix::io::Errno;
#[cfg(unix)]
use rustix::process::{Pid, Signal, WaitId, WaitIdOptions, kill_process_group, waitid};

/// The result of a command that finished, and closed its output, in time.
#[derive(Debug)]
pub struct BoundedOutput {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Win32 `CREATE_NO_WINDOW` process creation flag.
#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// Prevents console-subsystem child processes from opening a console window
/// (such as Windows Terminal) when spawned from a Windows GUI process.
pub fn configure_background_command(command: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(CREATE_NO_WINDOW);
    }
    command
}

/// Runs `command` (program, arguments, cwd and environment already set),
/// feeding `stdin` when given and closing it otherwise, and captures its
/// output. A spawn failure is returned as is; a command that has not exited and
/// closed both output pipes when `timeout` passes is killed with its process
/// group and reported as `ErrorKind::TimedOut`.
pub fn run_bounded_capturing_output(
    command: &mut Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
) -> io::Result<BoundedOutput> {
    run_bounded(command, stdin, timeout, Stdio::piped)
}

/// Run with the same process-group deadline, discarding both streams at spawn.
pub fn run_bounded_discarding_output(
    command: &mut Command,
    timeout: Duration,
) -> io::Result<ExitStatus> {
    run_bounded(command, None, timeout, Stdio::null).map(|output| output.status)
}

/// Keeps a git command run in a managed workspace directory out of the repositories around it.
pub fn stop_git_discovery(command: &mut Command) {
    if let Some(ceiling) = command
        .get_current_dir()
        .and_then(crate::managed_workspace::git_ceiling)
    {
        command.env("GIT_CEILING_DIRECTORIES", ceiling);
    }
}

#[cfg(unix)]
fn run_bounded(
    command: &mut Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
    output: fn() -> Stdio,
) -> io::Result<BoundedOutput> {
    stop_git_discovery(command);
    let deadline = Instant::now() + timeout;
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = command
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(output())
        .stderr(output())
        .process_group(0)
        .spawn()?;
    let pid = Pid::from_child(&child);
    if let Some(input) = stdin
        && let Some(mut pipe) = child.stdin.take()
    {
        let input = input.to_vec();
        // A writer thread keeps a child that never reads its stdin from blocking us.
        thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    let stdout = spawn_reader(child.stdout.take());
    let stderr = spawn_reader(child.stderr.take());
    let (exited, wait_exited) = mpsc::channel();
    thread::spawn(move || {
        loop {
            match waitid(
                WaitId::Pid(pid),
                WaitIdOptions::EXITED | WaitIdOptions::NOWAIT,
            ) {
                Err(Errno::INTR) => {}
                Ok(_) => {
                    let _ = exited.send(());
                    return;
                }
                // Dropping the sender reports that the exit cannot be observed.
                Err(_) => return,
            }
        }
    });
    let timed_out = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{program} did not finish within {timeout:?}"),
        )
    };
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let finished = wait_exited
        .recv_timeout(remaining())
        .map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => timed_out(),
            mpsc::RecvTimeoutError::Disconnected => {
                io::Error::other(format!("could not observe {program} exiting"))
            }
        })
        .and_then(|()| {
            let stdout = collect(stdout, remaining()).ok_or_else(timed_out)?;
            let stderr = collect(stderr, remaining()).ok_or_else(timed_out)?;
            Ok((stdout, stderr))
        });
    match finished {
        Ok((stdout, stderr)) => Ok(BoundedOutput {
            status: child.wait()?,
            stdout,
            stderr,
        }),
        Err(error) => {
            let _ = kill_process_group(pid, Signal::KILL);
            let _ = child.wait();
            Err(error)
        }
    }
}

#[cfg(not(unix))]
fn run_bounded(
    command: &mut Command,
    stdin: Option<&[u8]>,
    timeout: Duration,
    output: fn() -> Stdio,
) -> io::Result<BoundedOutput> {
    stop_git_discovery(command);
    let deadline = Instant::now() + timeout;
    let program = command.get_program().to_string_lossy().into_owned();
    let mut child = configure_background_command(command)
        .stdin(if stdin.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .stdout(output())
        .stderr(output())
        .spawn()?;
    if let Some(input) = stdin
        && let Some(mut pipe) = child.stdin.take()
    {
        let input = input.to_vec();
        // A writer thread keeps a child that never reads its stdin from blocking us.
        thread::spawn(move || {
            let _ = pipe.write_all(&input);
        });
    }
    let stdout = spawn_reader(child.stdout.take());
    let stderr = spawn_reader(child.stderr.take());
    let timed_out = || {
        io::Error::new(
            io::ErrorKind::TimedOut,
            format!("{program} did not finish within {timeout:?}"),
        )
    };
    let remaining = || deadline.saturating_duration_since(Instant::now());
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) => {
                let left = remaining();
                if left.is_zero() {
                    let _ = child.kill();
                    let _ = child.wait();
                    return Err(timed_out());
                }
                thread::sleep(left.min(Duration::from_millis(10)));
            }
            Err(error) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(error);
            }
        }
    };
    let stdout = collect(stdout, remaining()).ok_or_else(timed_out)?;
    let stderr = collect(stderr, remaining()).ok_or_else(timed_out)?;
    Ok(BoundedOutput {
        status,
        stdout,
        stderr,
    })
}

fn spawn_reader<R: Read + Send + 'static>(pipe: Option<R>) -> Option<mpsc::Receiver<Vec<u8>>> {
    let mut pipe = pipe?;
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = pipe.read_to_end(&mut bytes);
        let _ = sender.send(bytes);
    });
    Some(receiver)
}

/// A reader's output, or `None` when its pipe is still open at the deadline.
fn collect(reader: Option<mpsc::Receiver<Vec<u8>>>, budget: Duration) -> Option<Vec<u8>> {
    let Some(reader) = reader else {
        return Some(Vec::new());
    };
    match reader.recv_timeout(budget) {
        Ok(bytes) => Some(bytes),
        Err(mpsc::RecvTimeoutError::Disconnected) => Some(Vec::new()),
        Err(mpsc::RecvTimeoutError::Timeout) => None,
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn a_descendant_holding_the_output_open_cannot_outlive_the_deadline() {
        let started = Instant::now();
        let error = run_bounded_capturing_output(
            Command::new("sh").args(["-c", "sleep 30 & printf done"]),
            None,
            Duration::from_millis(300),
        )
        .expect_err("held pipe");
        assert_eq!(error.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() < Duration::from_secs(10));
    }

    #[test]
    fn configure_background_command_allows_execution() {
        let mut command = Command::new("sh");
        command.args(["-c", "true"]);
        let status = configure_background_command(&mut command)
            .status()
            .expect("sh runs");
        assert!(status.success());
    }

    #[test]
    fn captures_output_of_a_finished_command() {
        let output = run_bounded_capturing_output(
            Command::new("sh").args(["-c", "cat; printf err >&2; exit 2"]),
            Some(b"in"),
            Duration::from_secs(10),
        )
        .expect("sh runs");
        assert_eq!(output.status.code(), Some(2));
        assert_eq!(output.stdout, b"in");
        assert_eq!(output.stderr, b"err");
    }
}
