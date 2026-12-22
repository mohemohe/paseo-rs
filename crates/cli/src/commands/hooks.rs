//! `hooks <agent> <event>`: what the installed agent hooks run to report activity to the
//! daemon that owns the terminal. It never fails, so it cannot disturb the agent.

use std::io::{IsTerminal, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::sync::mpsc;
use std::time::Duration;

use clap::{Arg, ArgMatches, Command};
use serde_json::json;

const STDIN_TIMEOUT: Duration = Duration::from_millis(100);
const REPORT_TIMEOUT: Duration = Duration::from_millis(500);

pub fn command() -> Command {
    Command::new("hooks")
        .about("Record agent hook activity")
        .arg(Arg::new("agent").help("Agent hook source").required(true))
        .arg(Arg::new("event").help("Agent hook event").required(true))
}

pub fn run(matches: &ArgMatches) {
    let env = |name: &str| std::env::var(name).ok().filter(|value| !value.is_empty());
    let argument = |name: &str| matches.get_one::<String>(name).map(String::as_str);
    let (Some(terminal), Some(token), Some(url), Some(agent), Some(event)) = (
        env("PASEO_TERMINAL_ID"),
        env("PASEO_ACTIVITY_TOKEN"),
        env("PASEO_TERMINAL_ACTIVITY_URL"),
        argument("agent"),
        argument("event"),
    ) else {
        return;
    };
    let Some(state) = paseo_core::agent_hooks::resolve_activity(agent, event, read_stdin) else {
        return;
    };
    let body = json!({"terminalId": terminal, "token": token, "state": state}).to_string();
    let _ = report(&url, &body);
}

/// All of stdin, or `None` when the agent keeps it open without writing.
fn read_stdin() -> Option<String> {
    let mut stdin = std::io::stdin();
    if stdin.is_terminal() {
        return None;
    }
    let (sender, chunks) = mpsc::channel();
    std::thread::spawn(move || {
        let mut buffer = [0; 8192];
        while let Ok(read @ 1..) = stdin.read(&mut buffer) {
            if sender.send(buffer[..read].to_vec()).is_err() {
                return;
            }
        }
    });
    let mut text = Vec::new();
    loop {
        match chunks.recv_timeout(STDIN_TIMEOUT) {
            Ok(chunk) => text.extend(chunk),
            Err(mpsc::RecvTimeoutError::Disconnected) => return String::from_utf8(text).ok(),
            Err(mpsc::RecvTimeoutError::Timeout) => return None,
        }
    }
}

/// The daemon hands out plain loopback URLs.
fn report(url: &str, body: &str) -> Option<()> {
    let (host, path) = url.strip_prefix("http://")?.split_once('/')?;
    let address = host.to_socket_addrs().ok()?.next()?;
    let mut stream = TcpStream::connect_timeout(&address, REPORT_TIMEOUT).ok()?;
    stream.set_write_timeout(Some(REPORT_TIMEOUT)).ok()?;
    stream.set_read_timeout(Some(REPORT_TIMEOUT)).ok()?;
    let request = format!(
        "POST /{path} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).ok()?;
    // Hooks run one after another: the next report must not overtake this one.
    let _ = stream.read(&mut [0; 64]);
    Some(())
}
