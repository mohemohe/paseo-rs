//! The programs that run below terminals. One that ignores the hangup, such as a server started
//! with `nohup`, outlives its shell, so whoever ends the terminals for good has to end it too
//! (upstream `terminal-worker-processes.ts` and `terminal-worker-reaper.ts`).

use std::collections::{HashSet, VecDeque};
use std::io;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use paseo_core::process::{process_exists, signal_process};

use super::host::UnconfirmedTerminal;

/// How long a program may take to end when asked.
const GRACE: Duration = Duration::from_secs(2);
/// How long a program that was killed may take to go away.
const CONFIRM: Duration = Duration::from_secs(3);
/// The width of a date such as `Thu Dec 24 01:02:03 2026`.
const DATE: usize = 24;

#[derive(Clone, Debug, PartialEq)]
struct Program {
    pid: u32,
    parent: u32,
    /// The session, which only Linux tells.
    session: Option<u32>,
    /// Tells a program from a later one with the same pid.
    started: String,
}

fn parse(line: &str) -> Option<Program> {
    let mut rest = line;
    let mut word = || {
        let (word, tail) = rest.trim_start().split_once(' ')?;
        rest = tail;
        Some(word)
    };
    let pid = word()?.parse().ok()?;
    let parent = word()?.parse().ok()?;
    let session = match cfg!(target_os = "linux") {
        true => Some(word()?.parse().ok()?),
        false => None,
    };
    let state = word()?;
    let started = rest.trim();
    // One that ended is only waiting for its parent.
    (!state.starts_with('Z')).then(|| Program {
        pid,
        parent,
        session,
        started: started.get(..DATE).unwrap_or(started).to_owned(),
    })
}

fn table() -> io::Result<Vec<Program>> {
    let mut command = Command::new("ps");
    command.args(["-A", "-ww", "-o", "pid=", "-o", "ppid="]);
    if cfg!(target_os = "linux") {
        command.args(["-o", "sid="]);
    }
    let output = command
        .args(["-o", "stat=", "-o", "lstart="])
        .env("LC_ALL", "C")
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .output()?;
    let programs: Vec<_> = String::from_utf8_lossy(&output.stdout)
        .lines()
        .filter_map(parse)
        .collect();
    match programs.is_empty() {
        true => Err(io::Error::other("ps listed no processes")),
        false => Ok(programs),
    }
}

/// The programs that `roots` started, directly or not, and on Linux also the members of their
/// sessions. This process is none of them, even when it runs in such a terminal.
fn below(table: &[Program], roots: &[u32]) -> Vec<Program> {
    let own = std::process::id();
    let mut seen: HashSet<u32> = roots.iter().copied().chain([own]).collect();
    let mut queue: VecDeque<u32> = roots.iter().copied().collect();
    let mut found = Vec::new();
    while let Some(parent) = queue.pop_front() {
        for program in table {
            if (program.parent == parent || program.session == Some(parent))
                && seen.insert(program.pid)
            {
                queue.push_back(program.pid);
                found.push(program.clone());
            }
        }
    }
    found
}

/// The programs of terminals that are about to end. They have to be found before, since a program
/// loses its parent with its shell.
pub(super) struct Programs(Vec<Program>);

impl Programs {
    /// `roots` and everything below them.
    pub(super) fn of(roots: &[u32]) -> Self {
        Self::find(|table| {
            let named = table.iter().filter(|program| roots.contains(&program.pid));
            named.cloned().chain(below(table, roots)).collect()
        })
    }

    /// Everything below the process that holds a terminal.
    pub(super) fn below(host: u32) -> Self {
        Self::find(|table| below(table, &[host]))
    }

    fn find(select: impl Fn(&[Program]) -> Vec<Program>) -> Self {
        match table() {
            Ok(table) => Self(select(&table)),
            Err(error) => {
                tracing::warn!(%error, "Cannot list the programs of the terminals");
                Self(Vec::new())
            }
        }
    }

    /// Ends what the terminals left running, and returns what may still run.
    pub(super) fn finish(mut self) -> Vec<UnconfirmedTerminal> {
        for (force, wait) in [(false, GRACE), (true, CONFIRM)] {
            self.keep_running();
            for program in &self.0 {
                let _ = signal_process(program.pid, force);
            }
            let deadline = Instant::now() + wait;
            while !self.0.is_empty() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(50));
                self.0.retain(|program| process_exists(program.pid));
            }
        }
        self.keep_running();
        self.0
            .into_iter()
            .map(|program| UnconfirmedTerminal {
                pid: program.pid,
                role: "terminal program",
                reason: "still running",
                detail: "it did not end when killed".to_owned(),
            })
            .collect()
    }

    fn keep_running(&mut self) {
        self.0.retain(|program| process_exists(program.pid));
        if self.0.is_empty() {
            return;
        }
        // Without the table nothing tells whether a pid still means the same program.
        let table = table().unwrap_or_default();
        self.0.retain(|program| {
            table
                .iter()
                .any(|now| now.pid == program.pid && now.started == program.started)
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn program(pid: u32, parent: u32, session: Option<u32>) -> Program {
        Program {
            pid,
            parent,
            session,
            started: String::new(),
        }
    }

    #[test]
    fn finds_what_runs_below_a_shell() {
        let table = [
            program(12, 11, None),
            program(10, 1, None),
            program(11, 10, None),
            program(13, 1, Some(10)),
            program(14, 13, None),
            program(20, 1, None),
            program(std::process::id(), 11, None),
        ];
        let pids = |roots: &[u32]| -> Vec<u32> {
            let mut pids: Vec<_> = below(&table, roots).iter().map(|own| own.pid).collect();
            pids.sort_unstable();
            pids
        };
        assert_eq!(pids(&[10]), [11, 12, 13, 14]);
        assert_eq!(pids(&[20, 11]), [12]);
    }

    #[test]
    fn lists_this_process() {
        let table = table().unwrap();
        let own = table.iter().find(|own| own.pid == std::process::id());
        let own = own.expect("ps lists every process");
        assert_eq!(own.parent, std::os::unix::process::parent_id());
        assert_eq!(own.started.len(), DATE, "{own:?}");
    }
}
