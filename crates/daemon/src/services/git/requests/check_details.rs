use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use super::super::GitInner;

use paseo_core::workspace_provisioning::expand_tilde;
use paseo_protocol::{
    CheckAnnotation, CheckDetails, CheckOutput, CheckoutForgeGetCheckDetailsRequest,
    CheckoutForgeGetCheckDetailsResponse, FailedJob, OptionalNullable, RequiredNullable,
    SessionOutboundMessage,
};
use serde::Deserialize;

use super::super::{
    GitRuntimeService,
    forge::{ForgeTarget, GhCli, forge_target},
    gitea::Tea,
    gitlab, mutation,
    snapshot::GitCli,
};
use crate::router::SessionContext;

impl GitRuntimeService {
    pub(crate) async fn handle_check_details(
        &self,
        ctx: &SessionContext,
        request: CheckoutForgeGetCheckDetailsRequest,
        legacy: bool,
    ) {
        let cwd = request.cwd.clone();
        let request_id = request.request_id.clone();
        let result = self.check_details(request).await;
        let (details, error) = match result {
            Ok(details) => (Some(details), None),
            Err(message) => (None, Some(mutation::unknown(message))),
        };
        let payload = Box::new(CheckoutForgeGetCheckDetailsResponse {
            cwd,
            success: details.is_some(),
            details,
            error: RequiredNullable::from(error),
            request_id,
        });
        ctx.send_session(if legacy {
            SessionOutboundMessage::CheckoutGithubGetCheckDetailsResponse { payload }
        } else {
            SessionOutboundMessage::CheckoutForgeGetCheckDetailsResponse { payload }
        })
        .await;
    }

    async fn check_details(
        &self,
        request: CheckoutForgeGetCheckDetailsRequest,
    ) -> Result<CheckDetails, String> {
        if request.check_run_id.is_none() && request.workflow_run_id.is_none() {
            return Err(
                "Check details request must address a check by checkRunId or workflowRunId".into(),
            );
        }
        let _permit = self
            .inner
            .forge_permits
            .acquire()
            .await
            .map_err(|e| e.to_string())?;
        let inner = self.inner.clone();
        let home = self.paseo_home().to_owned();
        tokio::task::spawn_blocking(move || {
            let cwd = PathBuf::from(expand_tilde(&request.cwd));
            match origin_target(&inner, &cwd) {
                ForgeTarget::GitHub { web_host } => github_details(
                    &GhCli {
                        program: &inner.gh_program,
                        cwd: &cwd,
                        host: &web_host,
                    },
                    &check_cache(&inner),
                    &request,
                ),
                ForgeTarget::GitLab { web_host } => gitlab::check_details(
                    &inner.glab_program,
                    &cwd,
                    &web_host,
                    request.change_request_number,
                    request.check_run_id,
                ),
                ForgeTarget::Gitea { web_host, .. } => Tea {
                    program: &inner.tea_program,
                    cwd: &cwd,
                }
                .check_details(&web_host, &home, &request),
                _ => Err(format!(
                    "No supported forge remote is configured for {}",
                    request.cwd
                )),
            }
        })
        .await
        .map_err(|e| e.to_string())?
    }
}

/// The forge `cwd`'s origin is on.
pub(super) fn origin_target(inner: &GitInner, cwd: &Path) -> ForgeTarget {
    let url = GitCli::new(cwd)
        .stdout(&["remote", "get-url", "origin"])
        .unwrap_or_default();
    inner.resolver.resolve(
        &url,
        forge_target(Some(&url)),
        &inner.gh_program,
        &inner.glab_program,
        &inner.tea_program,
        &inner.ssh_program,
        cwd,
    )
}

#[derive(Deserialize)]
struct Run {
    id: u64,
    name: Option<String>,
    #[serde(default)]
    status: OptionalNullable<String>,
    #[serde(default)]
    conclusion: OptionalNullable<String>,
    #[serde(default)]
    html_url: OptionalNullable<String>,
    #[serde(default)]
    details_url: OptionalNullable<String>,
    #[serde(default)]
    output: OptionalNullable<CheckOutput>,
    completed_at: Option<String>,
    check_suite: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct Annotation {
    path: Option<String>,
    start_line: Option<u64>,
    end_line: Option<u64>,
    annotation_level: Option<String>,
    message: Option<String>,
    title: Option<String>,
    raw_details: Option<String>,
}

impl From<Annotation> for CheckAnnotation {
    fn from(a: Annotation) -> Self {
        Self {
            path: a.path.filter(|s| !s.is_empty()),
            start_line: a.start_line,
            end_line: a.end_line,
            annotation_level: a.annotation_level.filter(|s| !s.is_empty()),
            message: a.message.filter(|s| !s.is_empty()),
            title: a.title.filter(|s| !s.is_empty()),
            raw_details: a.raw_details.filter(|s| !s.is_empty()),
        }
    }
}

const DETAILS_TTL: Duration = Duration::from_secs(30);

#[derive(PartialEq)]
struct DetailsKey {
    host: String,
    cwd: String,
    owner: String,
    name: String,
    check: u64,
    workflow: Option<u64>,
}

type DetailsSlot = Arc<Mutex<Option<(Instant, CheckDetails)>>>;
type LogKey = (String, u64, String);
type LogTail = (String, bool);

#[derive(Default)]
struct CheckCache {
    details: Mutex<VecDeque<(DetailsKey, DetailsSlot)>>,
    logs: Mutex<VecDeque<(LogKey, LogTail)>>,
}

// GitRuntimeService clones share GitInner. Keep separate caches for separate
// runtimes without extending their lifetime, pruning retired ones on access.
fn check_cache(inner: &Arc<GitInner>) -> Arc<CheckCache> {
    type Entry = (Weak<GitInner>, Arc<CheckCache>);
    static CACHES: Mutex<Vec<Entry>> = Mutex::new(Vec::new());
    let mut caches = CACHES.lock().unwrap_or_else(|e| e.into_inner());
    caches.retain(|(owner, _)| owner.strong_count() > 0);
    let owner = Arc::downgrade(inner);
    if let Some((_, cache)) = caches.iter().find(|(id, _)| id.ptr_eq(&owner)) {
        return cache.clone();
    }
    let cache = Arc::new(CheckCache::default());
    caches.push((owner, cache.clone()));
    cache
}

impl GitRuntimeService {
    pub(super) fn invalidate_check_details(&self, cwd: &str) {
        check_cache(&self.inner).invalidate(cwd);
    }
}

impl CheckCache {
    fn invalidate(&self, cwd: &str) {
        self.details
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|(key, _)| key.cwd != cwd);
    }

    fn details(
        &self,
        key: DetailsKey,
        fetch: impl FnOnce() -> Result<CheckDetails, String>,
    ) -> Result<CheckDetails, String> {
        // Only identical reads wait on each other during gh calls. Removing a
        // slot on invalidation also detaches any pending result.
        let slot = {
            let mut entries = self.details.lock().unwrap_or_else(|e| e.into_inner());
            let slot = take_entry(&mut entries, &key).unwrap_or_default();
            entries.push_back((key, slot.clone()));
            if entries.len() > 1024 {
                entries.pop_front();
            }
            slot
        };
        let mut entry = slot.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((at, details)) = entry.as_ref()
            && at.elapsed() < DETAILS_TTL
        {
            return Ok(details.clone());
        }
        let details = fetch()?;
        *entry = Some((Instant::now(), details.clone()));
        Ok(details)
    }

    fn log(&self, key: LogKey, fetch: impl FnOnce() -> Result<String, String>) -> Option<LogTail> {
        {
            let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(value) = take_entry(&mut logs, &key) {
                logs.push_back((key, value.clone()));
                return Some(value);
            }
        }
        let log = fetch().ok()?;
        let tail = log_tail(&log);
        let value = (tail.to_owned(), tail.len() != log.len());
        let mut logs = self.logs.lock().unwrap_or_else(|e| e.into_inner());
        take_entry(&mut logs, &key);
        logs.push_back((key, value.clone()));
        if logs.len() > 128 {
            logs.pop_front();
        }
        Some(value)
    }
}

fn take_entry<K: PartialEq, V>(entries: &mut VecDeque<(K, V)>, key: &K) -> Option<V> {
    let index = entries.iter().position(|(k, _)| k == key)?;
    entries.remove(index).map(|(_, value)| value)
}

fn github_details(
    gh: &GhCli<'_>,
    cache: &CheckCache,
    request: &CheckoutForgeGetCheckDetailsRequest,
) -> Result<CheckDetails, String> {
    cached_details(cache, gh.host, request, |path| {
        gh.run(&["api", path]).map_err(|e| e.message())
    })
}

fn cached_details(
    cache: &CheckCache,
    host: &str,
    request: &CheckoutForgeGetCheckDetailsRequest,
    api: impl Fn(&str) -> Result<String, String>,
) -> Result<CheckDetails, String> {
    let (Some(owner), Some(name)) = (&request.repo_owner, &request.repo_name) else {
        return Err("GitHub getCheckDetails requires repoOwner and repoName".into());
    };
    let id = request
        .check_run_id
        .ok_or("GitHub getCheckDetails requires checkRunId")?;
    cache.details(
        DetailsKey {
            host: host.to_owned(),
            cwd: expand_tilde(&request.cwd),
            owner: owner.clone(),
            name: name.clone(),
            check: id,
            workflow: request.workflow_run_id,
        },
        || {
            let repo = format!("repos/{owner}/{name}");
            let path = format!("{repo}/check-runs/{id}");
            let run: Run = serde_json::from_str(&api(&path)?).map_err(|e| e.to_string())?;
            let raw = api(&format!("{path}/annotations?per_page=20"))?;
            let annotations = serde_json::from_str::<Vec<Annotation>>(&raw).unwrap_or_default();
            let workflow = request.workflow_run_id.or_else(|| {
                run.check_suite
                    .as_ref()?
                    .pointer("/workflow_run/id")?
                    .as_u64()
            });
            let mut truncated = annotations.len() >= 20;
            let mut failed_jobs = Vec::new();
            if let Some(workflow_id) = workflow {
                let path = format!("{repo}/actions/runs/{workflow_id}/jobs?per_page=100");
                let response: serde_json::Value =
                    serde_json::from_str(&api(&path)?).map_err(|e| e.to_string())?;
                let jobs = serde_json::from_value::<Vec<Run>>(response["jobs"].clone())
                    .unwrap_or_default();
                truncated |= jobs.len() >= 100;
                for job in jobs.into_iter().filter(|job| {
                    matches!(
                        job.conclusion.as_value().map(String::as_str),
                        Some("failure" | "cancelled" | "timed_out" | "action_required")
                    )
                }) {
                    if failed_jobs.len() == 5 {
                        truncated = true;
                        break;
                    }
                    let mut failed = FailedJob {
                        job_id: job.id,
                        name: job.name.unwrap_or_default(),
                        status: job.status,
                        conclusion: job.conclusion,
                        url: job.html_url,
                        ..Default::default()
                    };
                    if let Some((tail, capped)) = cache.log(
                        (
                            host.to_owned(),
                            job.id,
                            job.completed_at.unwrap_or_default(),
                        ),
                        || api(&format!("{repo}/actions/jobs/{}/logs", job.id)),
                    ) {
                        failed.log_tail = Some(tail);
                        failed.log_truncated = Some(capped);
                        truncated |= capped;
                    }
                    failed_jobs.push(failed);
                }
            }
            Ok(CheckDetails {
                check_run_id: run.id,
                workflow_run_id: workflow.map_or(OptionalNullable::Null, OptionalNullable::Value),
                name: run.name.unwrap_or_default(),
                status: run.status,
                conclusion: run.conclusion,
                url: run.html_url,
                details_url: run.details_url,
                output: run.output,
                annotations: annotations.into_iter().map(Into::into).collect(),
                failed_jobs,
                truncated,
                pipeline: OptionalNullable::Missing,
            })
        },
    )
}

fn log_tail(log: &str) -> &str {
    // Like split("\n").slice(-200), a trailing newline counts as an empty line.
    let start = log.rmatch_indices('\n').nth(199).map_or(0, |(i, _)| i + 1);
    let byte_limit = log.ceil_char_boundary(log.len().saturating_sub(16 * 1024));
    &log[start.max(byte_limit)..]
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;

    #[test]
    fn details_and_logs_are_host_scoped_and_logs_survive_invalidation() {
        let cache = CheckCache::default();
        let mut request = CheckoutForgeGetCheckDetailsRequest {
            cwd: "/checkout".into(),
            repo_owner: Some("owner".into()),
            repo_name: Some("repo".into()),
            check_run_id: Some(1),
            workflow_run_id: Some(2),
            change_request_number: None,
            request_id: "first".into(),
        };
        let calls = Cell::new(0);
        let api = |path: &str| {
            calls.set(calls.get() + 1);
            Ok(match path {
                "repos/owner/repo/check-runs/1" => r#"{"id":1}"#,
                "repos/owner/repo/check-runs/1/annotations?per_page=20" => "[]",
                "repos/owner/repo/actions/runs/2/jobs?per_page=100" => {
                    r#"{"jobs":[{"id":3,"conclusion":"failure","completed_at":"done"}]}"#
                }
                "repos/owner/repo/actions/jobs/3/logs" => "failed",
                _ => panic!("unexpected path {path}"),
            }
            .to_owned())
        };
        let first = cached_details(&cache, "github.com", &request, api).unwrap();
        assert_eq!(first.failed_jobs[0].log_tail.as_deref(), Some("failed"));
        assert_eq!(calls.get(), 4);
        request.request_id = "second".into();
        assert_eq!(
            cached_details(&cache, "github.com", &request, api).unwrap(),
            first
        );
        assert_eq!(calls.get(), 4);
        let enterprise = cached_details(&cache, "git.example.org", &request, |path| {
            let value = api(path)?;
            Ok(if path.ends_with("/logs") {
                "enterprise".into()
            } else {
                value
            })
        })
        .unwrap();
        assert_eq!(
            enterprise.failed_jobs[0].log_tail.as_deref(),
            Some("enterprise")
        );
        assert_eq!(calls.get(), 8);
        cache.invalidate(&request.cwd);
        assert_eq!(
            cached_details(&cache, "github.com", &request, api).unwrap(),
            first
        );
        assert_eq!(calls.get(), 11);
    }
}
