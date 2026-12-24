//! The HTTP API of a Hub (upstream `commands/hub/hub-client`).
use std::time::Duration;

use paseo_core::http_client::{HttpRequest, HttpResponse};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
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

/// What a Hub answered to a request that failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub status: u16,
    pub code: Option<String>,
}

#[derive(Clone, Debug)]
pub struct HubError {
    pub error: CliError,
    /// `None` if there was no answer.
    pub problem: Option<Problem>,
}

impl From<CliError> for HubError {
    fn from(error: CliError) -> Self {
        Self {
            error,
            problem: None,
        }
    }
}

impl From<HubError> for CliError {
    fn from(error: HubError) -> Self {
        error.error
    }
}

struct Request<'a> {
    method: &'static str,
    origin: &'a str,
    path: &'a str,
    api_key: Option<&'a str>,
    body: Option<Value>,
    success: u16,
    timeout: Duration,
    /// What failed, for the message.
    failure: &'static str,
}

impl Request<'_> {
    async fn send<T: DeserializeOwned>(self) -> Result<T, HubError> {
        let url = format!("{}{}", self.origin, self.path);
        let (method, bearer) = (self.method, self.api_key.map(str::to_owned));
        let (body, timeout) = (self.body.map(|body| body.to_string()), self.timeout);
        let sent = tokio::task::spawn_blocking(move || {
            HttpRequest {
                method,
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

fn malformed() -> HubError {
    CliError::new("HUB_INVALID_RESPONSE", "Hub returned a malformed response.").into()
}

/// The organization that a credential belongs to.
#[derive(Clone, Copy)]
pub struct Organization<'a> {
    pub origin: &'a str,
    pub api_key: &'a str,
}

#[derive(Deserialize, Serialize)]
pub struct Project {
    pub id: String,
    pub slug: String,
    pub name: String,
}

#[derive(Clone, Deserialize)]
pub struct Trigger {
    /// Safe as the name of a file.
    pub name: String,
    pub enabled: bool,
    pub format: String,
    pub yaml: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledTrigger {
    pub trigger_id: String,
    pub name: String,
    pub revision_id: String,
    pub version: u64,
    pub active: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InstalledConfiguration {
    pub project_slug: String,
    pub version: u64,
    pub version_id: String,
    pub active: bool,
}

/// What triggers can name.
#[derive(Deserialize)]
pub struct Resources {
    pub daemons: Vec<DaemonResource>,
    pub github: Vec<GithubResource>,
    pub discord: Vec<DiscordResource>,
    pub slack: Vec<SlackResource>,
}

#[derive(Deserialize)]
pub struct DaemonResource {
    pub id: String,
    pub slug: String,
}

#[derive(Deserialize)]
pub struct GithubResource {
    pub slug: String,
    pub repositories: Vec<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DiscordResource {
    pub slug: String,
    pub guild_name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SlackResource {
    pub slug: String,
    pub team_name: String,
}

/// A file of a project bundle.
#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
pub struct BundleFile {
    pub path: String,
    pub content: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ManualRun<'a> {
    pub project_slug: &'a str,
    pub trigger: &'a str,
    pub actor: &'a str,
    pub delivery_key: &'a str,
    /// Leading `name=value` tokens, then the prompt.
    pub input: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct StartedRun {
    pub delivery_key: String,
    pub provider_event_receipt_id: String,
    pub trigger_run_id: String,
    pub configured_trigger_name: String,
    pub workflow_status: String,
}

impl<'a> Organization<'a> {
    fn request(
        self,
        method: &'static str,
        path: &'a str,
        body: Option<Value>,
        failure: &'static str,
    ) -> Request<'a> {
        Request {
            method,
            origin: self.origin,
            path,
            api_key: Some(self.api_key),
            body,
            success: 200,
            timeout: TIMEOUT,
            failure,
        }
    }

    fn create(self, path: &'a str, body: Option<Value>, failure: &'static str) -> Request<'a> {
        Request {
            success: 201,
            ..self.request("POST", path, body, failure)
        }
    }

    pub async fn projects(self) -> Result<Vec<Project>, HubError> {
        #[derive(Deserialize)]
        struct Listed {
            projects: Vec<Project>,
        }
        let failure = "Hub project listing failed";
        let request = self.request("GET", "/api/v1/projects", None, failure);
        Ok(request.send::<Listed>().await?.projects)
    }

    pub async fn triggers(self) -> Result<Vec<Trigger>, HubError> {
        #[derive(Deserialize)]
        struct Listed {
            triggers: Vec<Trigger>,
        }
        let failure = "Hub trigger listing failed";
        let request = self.request("GET", "/api/v1/triggers", None, failure);
        let Listed { triggers } = request.send().await?;
        if triggers.iter().any(|trigger| !is_name(&trigger.name)) {
            return Err(malformed());
        }
        Ok(triggers)
    }

    /// Returns the name of the trigger.
    pub async fn validate_trigger(self, yaml: &str) -> Result<String, HubError> {
        #[derive(Deserialize)]
        struct Validated {
            name: String,
        }
        let path = "/api/v1/triggers/validate";
        let failure = "Hub trigger validation failed";
        let request = self.request("POST", path, Some(json!({"yaml": yaml})), failure);
        Ok(request.send::<Validated>().await?.name)
    }

    pub async fn install_trigger(self, yaml: &str) -> Result<InstalledTrigger, HubError> {
        let path = "/api/v1/triggers/install";
        let failure = "Hub trigger deployment failed";
        let request = self.create(path, Some(json!({"yaml": yaml})), failure);
        request.send().await
    }

    pub async fn resources(self) -> Result<Resources, HubError> {
        let path = "/api/v1/configuration-resources";
        let failure = "Hub configuration resource listing failed";
        self.request("GET", path, None, failure).send().await
    }

    /// Returns the slug of the project.
    pub async fn validate_configuration(
        self,
        project: &str,
        files: &[BundleFile],
    ) -> Result<String, HubError> {
        #[derive(Deserialize)]
        #[serde(rename_all = "camelCase")]
        struct Validated {
            project_slug: String,
        }
        let path = "/api/v1/configurations/validate";
        let failure = "Hub configuration validation failed";
        let body = json!({"projectSlug": project, "files": files});
        let request = self.request("POST", path, Some(body), failure);
        Ok(request.send::<Validated>().await?.project_slug)
    }

    pub async fn install_configuration(
        self,
        project: &str,
        files: &[BundleFile],
    ) -> Result<InstalledConfiguration, HubError> {
        let path = "/api/v1/configurations/install";
        let body = json!({"projectSlug": project, "files": files});
        let request = self.create(path, Some(body), "Hub deployment failed");
        request.send().await
    }

    pub async fn run(self, run: &ManualRun<'_>) -> Result<StartedRun, HubError> {
        let body = Some(json!(run));
        let request = self.request("POST", "/api/v1/manual-runs", body, "Hub manual run failed");
        request.send().await
    }

    pub async fn enrollment_token(self) -> Result<String, HubError> {
        #[derive(Deserialize)]
        struct Issued {
            token: String,
        }
        let path = "/api/v1/daemons/enrollment-tokens";
        let failure = "Hub daemon enrollment authorization failed";
        let Issued { token } = self.create(path, None, failure).send().await?;
        if token.len() < MIN_SECRET {
            return Err(malformed());
        }
        Ok(token)
    }
}

/// Of triggers and their inputs.
pub fn is_name(name: &str) -> bool {
    name.starts_with(|first: char| first.is_ascii_lowercase())
        && name
            .bytes()
            .all(|byte| matches!(byte, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

pub async fn start_authorization(origin: &str) -> Result<Authorization, HubError> {
    let post = Request {
        method: "POST",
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
) -> Result<Poll, HubError> {
    let post = Request {
        method: "POST",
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
        Err(error) if error.error.code == "HUB_NETWORK_ERROR" => Ok(Poll::RetryLater),
        polled => polled,
    }
}

/// Upstream `hubRequestFailure`.
fn failure(response: &HttpResponse, what: &str, secret: Option<&str>) -> HubError {
    let status = response.status;
    let answered = |error: CliError, code: Option<&str>| HubError {
        error,
        problem: Some(Problem {
            status,
            code: code.map(str::to_owned),
        }),
    };
    let content_type = response.content_type.to_ascii_lowercase();
    if !content_type.contains("application/problem+json") {
        let message = format!("{what} with HTTP {status}.");
        return answered(CliError::new("HUB_REQUEST_FAILED", message), None);
    }
    let invalid = |how: &str| {
        let message = format!("Hub returned {how} problem details for HTTP {status}.");
        answered(CliError::new("HUB_INVALID_RESPONSE", message), None)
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
    let mut error = CliError::new(code, redact(message));
    if !details.is_empty() {
        error = error.with_details(redact(details.join("\n")));
    }
    answered(error, text("code"))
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
        } = failure(&response, "It failed", Some("sesame")).error;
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
