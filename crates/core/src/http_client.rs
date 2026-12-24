//! Requests to a JSON API over `curl`, which knows the proxies and the certificates of the
//! system.
use std::process::Command;
use std::time::Duration;

use url::{Host, Url};

use crate::bounded_command::{configure_background_command, run_bounded_capturing_output};

/// Separates the body from what `curl` says about the response.
const MARKER: &str = "\nresponse:";

pub struct HttpRequest<'a> {
    pub method: &'a str,
    pub url: &'a str,
    pub bearer: Option<&'a str>,
    /// Sent as `application/json`.
    pub body: Option<String>,
    pub timeout: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpResponse {
    pub status: u16,
    /// Empty if the server named none.
    pub content_type: String,
    pub body: String,
}

impl HttpResponse {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Why there is no response.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HttpError {
    TimedOut,
    Failed(String),
}

impl HttpRequest<'_> {
    /// The `curl --config` file. It travels on stdin, as it carries the credential.
    fn config(&self) -> Result<String, String> {
        let url = Url::parse(self.url).map_err(|error| error.to_string())?;
        let quote = |text: &str| format!("\"{}\"", text.replace('\\', "\\\\").replace('"', "\\\""));
        let mut lines = vec![
            format!("url = {}", quote(url.as_str())),
            format!("request = {}", quote(self.method)),
            // `curl` would otherwise wait for a `100 Continue` before a long body.
            "header = \"Expect:\"".to_owned(),
        ];
        let local = match url.host() {
            Some(Host::Domain(name)) => name == "localhost",
            Some(Host::Ipv4(ip)) => ip.is_loopback(),
            Some(Host::Ipv6(ip)) => ip.is_loopback(),
            None => false,
        };
        if local {
            lines.push("noproxy = \"*\"".to_owned());
        }
        if let Some(bearer) = self.bearer {
            if bearer.chars().any(char::is_control) {
                return Err("The credential is not valid".to_owned());
            }
            let header = format!("Authorization: Bearer {bearer}");
            lines.push(format!("header = {}", quote(&header)));
        }
        if let Some(body) = &self.body {
            lines.push("header = \"Content-Type: application/json\"".to_owned());
            lines.push(format!("data-raw = {}", quote(body)));
        }
        Ok(lines.join("\n") + "\n")
    }

    /// Blocks until there is a response. Redirects are not followed.
    pub fn send(&self) -> Result<HttpResponse, HttpError> {
        let config = self.config().map_err(HttpError::Failed)?;
        let mut command = Command::new("curl");
        configure_background_command(&mut command)
            // `-q` comes first: it skips `~/.curlrc`.
            .args(["-q", "--silent", "--show-error", "--globoff"])
            .args(["--proto", "=http,https", "--config", "-"])
            .args(["--max-time", &self.timeout.as_secs_f64().to_string()])
            .arg("--write-out")
            .arg(format!("{MARKER}%{{http_code}} %{{content_type}}"));
        let grace = self.timeout + Duration::from_secs(5);
        let output = run_bounded_capturing_output(&mut command, Some(config.as_bytes()), grace)
            .map_err(|error| match error.kind() {
                std::io::ErrorKind::TimedOut => HttpError::TimedOut,
                _ => HttpError::Failed(format!("Failed to run curl: {error}")),
            })?;
        if !output.status.success() {
            return Err(match output.status.code() {
                Some(28) => HttpError::TimedOut,
                _ => HttpError::Failed(String::from_utf8_lossy(&output.stderr).trim().to_owned()),
            });
        }
        let text = String::from_utf8_lossy(&output.stdout);
        let parsed = text.rsplit_once(MARKER).and_then(|(body, about)| {
            let (status, content_type) = about.split_once(' ')?;
            Some(HttpResponse {
                status: status.parse().ok()?,
                content_type: content_type.trim().to_owned(),
                body: body.to_owned(),
            })
        });
        parsed.ok_or_else(|| HttpError::Failed("curl reported no response".to_owned()))
    }
}

#[cfg(test)]
mod tests {
    use std::io::{Read as _, Write as _};
    use std::net::TcpListener;
    use std::thread;

    use super::*;

    #[test]
    fn a_request_carries_its_credential_and_its_body() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/api?x=1", listener.local_addr().unwrap());
        let body = r#"{"name":"a \"quoted\" \\ name\n"}"#.to_owned();
        let expected = body.clone();
        let served = thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut request = Vec::new();
            let mut byte = [0];
            while !request.ends_with(expected.as_bytes()) {
                assert_eq!(stream.read(&mut byte).unwrap(), 1);
                request.push(byte[0]);
            }
            let answer = "HTTP/1.1 422 No\r\nContent-Type: application/problem+json\r\n\
                          Content-Length: 4\r\nConnection: close\r\n\r\n{}\r\n";
            stream.write_all(answer.as_bytes()).unwrap();
            String::from_utf8(request).unwrap()
        });
        let request = HttpRequest {
            method: "PATCH",
            url: &url,
            bearer: Some("tok\"en"),
            body: Some(body),
            timeout: Duration::from_secs(10),
        };
        let response = request.send().unwrap();
        assert_eq!(response.status, 422);
        assert!(!response.ok());
        assert_eq!(response.content_type, "application/problem+json");
        assert_eq!(response.body, "{}\r\n");
        let request = served.join().unwrap();
        assert!(request.starts_with("PATCH /api?x=1 HTTP/1.1\r\n"));
        assert!(request.contains("Authorization: Bearer tok\"en\r\n"));
        assert!(request.contains("Content-Type: application/json\r\n"));
    }

    #[test]
    fn a_silent_server_times_out_and_a_closed_port_fails() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/", listener.local_addr().unwrap());
        let send = || {
            let request = HttpRequest {
                method: "GET",
                url: &url,
                bearer: None,
                body: None,
                timeout: Duration::from_millis(300),
            };
            request.send()
        };
        assert_eq!(send(), Err(HttpError::TimedOut));
        drop(listener);
        assert!(matches!(send(), Err(HttpError::Failed(_))));
    }
}
