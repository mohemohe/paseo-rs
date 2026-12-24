//! Process operations for daemon owners.
use std::io;

/// Send SIGTERM or, with force, SIGKILL. A missing process returns Ok(false).
pub fn signal_process(pid: u32, force: bool) -> io::Result<bool> {
    if pid == 0 || pid > i32::MAX as u32 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid pid"));
    }
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process};
        let pid = Pid::from_raw(pid as i32).expect("positive pid");
        match kill_process(pid, if force { Signal::KILL } else { Signal::TERM }) {
            Ok(()) => Ok(true),
            Err(rustix::io::Errno::SRCH) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = force;
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Send SIGTERM or, with force, SIGKILL to a process group. A missing group returns Ok(false).
pub fn signal_process_group(pgid: u32, force: bool) -> io::Result<bool> {
    if pgid == 0 || pgid > i32::MAX as u32 {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "invalid pgid"));
    }
    #[cfg(unix)]
    {
        use rustix::process::{Pid, Signal, kill_process_group};
        let pgid = Pid::from_raw(pgid as i32).expect("positive pgid");
        match kill_process_group(pgid, if force { Signal::KILL } else { Signal::TERM }) {
            Ok(()) => Ok(true),
            Err(rustix::io::Errno::SRCH) => Ok(false),
            Err(error) => Err(error.into()),
        }
    }
    #[cfg(not(unix))]
    {
        let _ = force;
        Err(io::ErrorKind::Unsupported.into())
    }
}

/// Leaves the session of the process that started this one, and with it its terminal and group.
#[cfg(unix)]
pub fn start_session() -> io::Result<()> {
    rustix::process::setsid()?;
    Ok(())
}

/// How wide the terminal on standard output is, when that is one.
pub fn terminal_columns() -> Option<u16> {
    #[cfg(unix)]
    {
        let size = rustix::termios::tcgetwinsize(io::stdout()).ok()?;
        (size.ws_col > 0).then_some(size.ws_col)
    }
    #[cfg(not(unix))]
    {
        None
    }
}

/// Permission denied still indicates a live process.
pub fn process_exists(pid: u32) -> bool {
    use crate::{NativePidLockSystem, PidLockSystem};
    NativePidLockSystem.pid_running(pid.into())
}

#[cfg(all(test, unix))]
#[test]
fn daemon_ops_signals() {
    use std::os::unix::process::ExitStatusExt;
    assert_eq!(
        signal_process(0, false).unwrap_err().kind(),
        io::ErrorKind::InvalidInput
    );
    assert!(!process_exists(0));
    for force in [false, true] {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let pid = child.id();
        assert!(process_exists(pid));
        assert!(signal_process(pid, force).unwrap());
        assert_eq!(
            child.wait().unwrap().signal(),
            Some(if force { 9 } else { 15 })
        );
        assert!(!process_exists(pid));
        assert!(!signal_process(pid, force).unwrap());
    }
}
