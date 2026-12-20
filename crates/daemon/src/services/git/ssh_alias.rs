//! Resolve SSH configuration without connecting. Limit stdout while reading,
//! including when a helper holds the pipe open after ssh exits.
use crate::services::workspace::remote::{is_valid_remote_host, normalize_host};
use std::{
    io::Read,
    path::Path,
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::{Duration, Instant},
};

pub(super) fn resolve(program: &Path, host: &str) -> Option<String> {
    const LIMIT: u64 = 1024 * 1024;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut command = Command::new(program);
    paseo_core::bounded_command::configure_background_command(&mut command);
    let mut child = command
        .args(["-G", host])
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let stdout = child.stdout.take()?;
    let (tx, rx) = mpsc::channel();
    thread::spawn(move || {
        let mut buf = String::new();
        let result = stdout
            .take(LIMIT + 1)
            .read_to_string(&mut buf)
            .ok()
            .filter(|n| *n <= LIMIT as usize)
            .map(|_| buf);
        let _ = tx.send(result);
    });
    if let Ok(Some(output)) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(status)) => return status.success().then(|| hostname(&output)).flatten(),
                Ok(None) => thread::sleep(Duration::from_millis(5)),
                Err(_) => break,
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
    None
}

fn hostname(output: &str) -> Option<String> {
    output.lines().find_map(|line| {
        let mut words = line.split_whitespace();
        if !words.next()?.eq_ignore_ascii_case("hostname") {
            return None;
        }
        let host = normalize_host(words.next()?);
        (is_valid_remote_host(&host) && words.next().is_none()).then_some(host)
    })
}

#[test]
fn parses_hostname_only() {
    assert_eq!(
        hostname("host work\n HostName GITHUB.COM.\n").as_deref(),
        Some("github.com")
    );
    assert_eq!(hostname("hostname -bad"), None);
}
