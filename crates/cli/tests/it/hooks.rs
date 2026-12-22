//! `hooks <agent> <event>` against a stand-in for the daemon's activity endpoint.

use std::io::{Read, Write};
use std::net::TcpListener;
use std::process::{Command, Output, Stdio};

use serde_json::{Value, json};

use crate::binary;

fn hooks(url: &str, event: &str, stdin: &str) -> Output {
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(binary::paseo_rs())
        .env("HOME", home.path())
        .env("PASEO_HOME", home.path())
        .env("PASEO_TERMINAL_ID", "term-1")
        .env("PASEO_ACTIVITY_TOKEN", "secret")
        .env("PASEO_TERMINAL_ACTIVITY_URL", url)
        .args(["hooks", "claude", event])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The command does not read stdin for events that need no payload.
    let _ = child.stdin.take().unwrap().write_all(stdin.as_bytes());
    child.wait_with_output().unwrap()
}

#[test]
fn reports_the_state_an_event_means() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!(
        "http://{}/api/terminal-activity",
        listener.local_addr().unwrap()
    );
    let requests = std::thread::spawn(move || {
        (0..2)
            .map(|_| {
                let (mut stream, _) = listener.accept().unwrap();
                let mut text = String::new();
                while !text.ends_with('}') {
                    let mut buffer = [0; 1024];
                    let read = stream.read(&mut buffer).unwrap();
                    assert_ne!(read, 0, "{text}");
                    text.push_str(std::str::from_utf8(&buffer[..read]).unwrap());
                }
                stream
                    .write_all(b"HTTP/1.1 204 No Content\r\n\r\n")
                    .unwrap();
                text
            })
            .collect::<Vec<_>>()
    });
    let silent = [
        hooks(
            &url,
            "Notification",
            r#"{"notification_type":"auth_success"}"#,
        ),
        hooks(&url, "Unknown", ""),
    ];
    let reported = [
        hooks(&url, "UserPromptSubmit", "{}"),
        hooks(
            &url,
            "Notification",
            r#"{"notification_type":"permission_prompt"}"#,
        ),
    ];
    for output in silent.iter().chain(&reported) {
        assert!(output.status.success(), "{output:?}");
        assert!(output.stdout.is_empty(), "{output:?}");
    }
    let requests = requests.join().unwrap();
    for (request, state) in requests.iter().zip(["running", "needs-input"]) {
        assert!(
            request.starts_with("POST /api/terminal-activity HTTP/1.1\r\n"),
            "{request}"
        );
        let body = request.split_once("\r\n\r\n").unwrap().1;
        assert_eq!(
            serde_json::from_str::<Value>(body).unwrap(),
            json!({"terminalId":"term-1","token":"secret","state":state})
        );
    }
}

#[test]
fn a_daemon_that_is_gone_does_not_disturb_the_agent() {
    let address = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap();
    let output = hooks(
        &format!("http://{address}/api/terminal-activity"),
        "Stop",
        "",
    );
    assert!(output.status.success(), "{output:?}");
    assert!(output.stderr.is_empty(), "{output:?}");
}
