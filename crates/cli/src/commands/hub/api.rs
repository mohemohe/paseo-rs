//! The HTTP API of a Hub (upstream `commands/hub/hub-client`).
use std::time::Duration;

use paseo_core::http_client::{HttpRequest, HttpResponse};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};

use crate::output::CliError;

const TIMEOUT: Duration = Duration::from_secs(15);
/// Of the codes and credentials a Hub issues.
const MIN_SECRET: usize = 32;

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Authorization {
    pub device_code: String,
    pub user_code: String,
    pub verification_uri_complete: String,
    pub expires_at: String,
    pub interval: u64,
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum Poll {
    Pending {
        interval: u64,
    },
    SlowDown {
        interval: u64,
    },
    Authorized {
        credential: String,
    },
    Denied,
    Expired,
    Disclosed,
    /// The Hub could not be reached.
    RetryLater,
}

struct Post<'a> {
    origin: &'a str,
    path: &'a str,
    api_key: Option<&'a str>,
    body: Option<Value>,
    success: u16,
    timeout: Duration,
    /// What failed, for the message.
    failure: &'static str,
}

impl Post<'_> {
    async fn send<T: DeserializeOwned>(self) -> Result<T, CliError> {
        let url = format!("{}{}", self.origin, self.path);
        let bearer = self.api_key.map(str::to_owned);
        let (body, timeout) = (self.body.map(|body| body.to_string()), self.timeout);
        let sent = tokio::task::spawn_blocking(move || {
            HttpRequest {
                method: "POST",
                url: &url,
                bearer: bearer.as_deref(),
                body,
                timeout,
            }
            .send()
        });
        let response = sent
            .await
            .map_err(|error| CliError::unknown(error.to_string()))?
            .map_err(|_| {
                CliError::new(
                    "HUB_NETWORK_ERROR",
                    format!(
                        "Could not reach Paseo Hub at {}. Check the Hub URL and network connection.",
                        self.origin
                    ),
                )
            })?;
        if response.status != self.success {
            return Err(failure(&response, self.failure, self.api_key));
        }
        serde_json::from_str(&response.body).map_err(|_| malformed())
    }
}

fn malformed() -> CliError {
    CliError::new("HUB_INVALID_RESPONSE", "Hub returned a malformed response.")
}

pub async fn start_authorization(origin: &str) -> Result<Authorization, CliError> {
    let post = Post {
        origin,
        path: "/api/v1/cli-authorizations",
        api_key: None,
        body: Some(json!({})),
        success: 201,
        timeout: TIMEOUT,
        failure: "Hub CLI login could not be started",
    };
    let started: Authorization = post.send().await?;
    let page = &started.verification_uri_complete;
    let valid = started.device_code.len() >= MIN_SECRET
        && started.interval >= 1
        && paseo_core::http_url::parse_http_url(page).is_ok()
        // It is shown on the terminal and may reach the browser.
        && !(page.chars().chain(started.user_code.chars())).any(char::is_control);
    valid.then_some(started).ok_or_else(malformed)
}

pub async fn poll_authorization(
    origin: &str,
    device_code: &str,
    timeout: Duration,
) -> Result<Poll, CliError> {
    let post = Post {
        origin,
        path: "/api/v1/cli-authorizations/poll",
        api_key: None,
        body: Some(json!({"deviceCode": device_code})),
        success: 200,
        timeout,
        failure: "Hub CLI login polling failed",
    };
    match post.send().await {
        Ok(Poll::Authorized { credential }) if credential.len() < MIN_SECRET => Err(malformed()),
        Ok(Poll::Pending { interval: 0 } | Poll::SlowDown { interval: 0 }) => Err(malformed()),
        Err(error) if error.code == "HUB_NETWORK_ERROR" => Ok(Poll::RetryLater),
        polled => polled,
    }
}

pub async fn enrollment_token(origin: &str, api_key: &str) -> Result<String, CliError> {
    #[derive(Deserialize)]
    struct Issued {
        token: String,
    }
    let post = Post {
        origin,
        path: "/api/v1/daemons/enrollment-tokens",
        api_key: Some(api_key),
        body: None,
        success: 201,
        timeout: TIMEOUT,
        failure: "Hub daemon enrollment authorization failed",
    };
    let Issued { token } = post.send().await?;
    if token.len() < MIN_SECRET {
        return Err(malformed());
    }
    Ok(token)
}

/// Upstream `hubRequestFailure`.
fn failure(response: &HttpResponse, what: &str, secret: Option<&str>) -> CliError {
    let status = response.status;
    let content_type = response.content_type.to_ascii_lowercase();
    if !content_type.contains("application/problem+json") {
        let message = format!("{what} with HTTP {status}.");
        return CliError::new("HUB_REQUEST_FAILED", message);
    }
    let invalid = |how: &str| {
        let message = format!("Hub returned {how} problem details for HTTP {status}.");
        CliError::new("HUB_INVALID_RESPONSE", message)
    };
    let Ok(problem) = serde_json::from_str::<Value>(&response.body) else {
        return invalid("malformed");
    };
    let told = problem.get("status");
    let Some(problem) = problem
        .as_object()
        .filter(|_| told.is_none_or(|told| *told == status))
    else {
        return invalid("nonconforming");
    };
    let text = |key: &str| problem.get(key).and_then(Value::as_str);
    let title = text("title").map_or_else(|| format!("{what} with HTTP {status}"), str::to_owned);
    let details = field_issues(problem);
    let message = match text("detail") {
        Some(detail) if details.is_empty() => format!("{title}: {detail}"),
        _ => title,
    };
    let redact = |text: String| match secret {
        Some(secret) if !secret.is_empty() => text.replace(secret, "[redacted]"),
        _ => text,
    };
    let code = match status {
        422 => "HUB_VALIDATION_FAILED",
        404 => "HUB_NOT_FOUND",
        _ => "HUB_REQUEST_FAILED",
    };
    let error = CliError::new(code, redact(message));
    if details.is_empty() {
        error
    } else {
        error.with_details(redact(details.join("\n")))
    }
}

/// What the Hub says about single fields, a line for each.
fn field_issues(problem: &Map<String, Value>) -> Vec<String> {
    if let Some(errors) = problem.get("errors").and_then(Value::as_object) {
        let messages = errors.iter().flat_map(|(field, messages)| {
            let messages = messages.as_array().into_iter().flatten();
            messages.filter_map(move |message| Some(format!("{field}: {}", message.as_str()?)))
        });
        return messages.collect();
    }
    let issues = problem.get("errors").or_else(|| problem.get("issues"));
    let issues = issues.and_then(Value::as_array).into_iter().flatten();
    issues
        .filter_map(|issue| {
            let message = issue["message"].as_str()?;
            let field = issue["field"].as_str().map(str::to_owned);
            Some(match field.or_else(|| issue_path(&issue["path"])) {
                Some(field) => format!("{field}: {message}"),
                None => message.to_owned(),
            })
        })
        .collect()
}

fn issue_path(path: &Value) -> Option<String> {
    if let Some(path) = path.as_str() {
        return Some(path.to_owned());
    }
    let mut formatted = String::new();
    for segment in path.as_array()? {
        match segment {
            Value::String(name) if formatted.is_empty() => formatted.push_str(name),
            Value::String(name) => formatted.push_str(&format!(".{name}")),
            index => formatted.push_str(&format!("[{index}]")),
        }
    }
    Some(formatted).filter(|path| !path.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn failed(status: u16, content_type: &str, body: Value) -> (String, String, Option<String>) {
        let response = HttpResponse {
            status,
            content_type: content_type.into(),
            body: body.to_string(),
        };
        let CliError {
            code,
            message,
            details,
            ..
        } = failure(&response, "It failed", Some("sesame"));
        (code, message, details)
    }

    #[test]
    fn a_refusal_says_what_the_hub_says_but_no_secret() {
        let problem = "application/problem+json; charset=utf-8";
        let told = |code: &str, message: &str, details: Option<&str>| {
            (code.into(), message.into(), details.map(str::to_owned))
        };
        assert_eq!(
            failed(502, "text/html", json!("down")),
            told("HUB_REQUEST_FAILED", "It failed with HTTP 502.", None)
        );
        let refused = json!({"title": "Unauthorized", "status": 401, "detail": "No sesame here"});
        assert_eq!(
            failed(401, problem, refused.clone()),
            told(
                "HUB_REQUEST_FAILED",
                "Unauthorized: No [redacted] here",
                None
            )
        );
        assert_eq!(failed(403, problem, refused).0, "HUB_INVALID_RESPONSE");
        assert_eq!(
            failed(404, problem, json!({})),
            told("HUB_NOT_FOUND", "It failed with HTTP 404", None)
        );
        for (errors, details) in [
            (
                json!({"name": ["is long", "is odd"]}),
                "name: is long\nname: is odd",
            ),
            (
                json!([{"path": ["on", 0, "a"], "message": "is odd"}, {"message": "Wrong"}]),
                "on[0].a: is odd\nWrong",
            ),
        ] {
            let body = json!({"title": "Invalid", "detail": "Look", "errors": errors});
            assert_eq!(
                failed(422, problem, body),
                told("HUB_VALIDATION_FAILED", "Invalid", Some(details))
            );
        }
    }
}
