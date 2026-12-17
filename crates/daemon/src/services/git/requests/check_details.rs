use std::path::PathBuf;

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
            let url = GitCli::new(&cwd)
                .stdout(&["remote", "get-url", "origin"])
                .unwrap_or_default();
            let target = inner.resolver.resolve(
                &url,
                forge_target(Some(&url)),
                &inner.gh_program,
                &inner.glab_program,
                &inner.tea_program,
                &inner.ssh_program,
                &cwd,
            );
            match target {
                ForgeTarget::GitHub { web_host } => github_details(
                    &GhCli {
                        program: &inner.gh_program,
                        cwd: &cwd,
                        host: &web_host,
                    },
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

fn api(gh: &GhCli<'_>, path: &str) -> Result<String, String> {
    gh.run(&["api", path]).map_err(|e| e.message())
}

fn github_details(
    gh: &GhCli<'_>,
    request: &CheckoutForgeGetCheckDetailsRequest,
) -> Result<CheckDetails, String> {
    let (Some(owner), Some(name)) = (&request.repo_owner, &request.repo_name) else {
        return Err("GitHub getCheckDetails requires repoOwner and repoName".into());
    };
    let id = request
        .check_run_id
        .ok_or("GitHub getCheckDetails requires checkRunId")?;
    let repo = format!("repos/{owner}/{name}");
    let path = format!("{repo}/check-runs/{id}");
    let run: Run = serde_json::from_str(&api(gh, &path)?).map_err(|e| e.to_string())?;
    let raw = api(gh, &format!("{path}/annotations?per_page=20"))?;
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
            serde_json::from_str(&api(gh, &path)?).map_err(|e| e.to_string())?;
        let jobs = serde_json::from_value::<Vec<Run>>(response["jobs"].clone()).unwrap_or_default();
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
            if let Ok(log) = api(gh, &format!("{repo}/actions/jobs/{}/logs", job.id)) {
                let tail = log_tail(&log);
                failed.log_tail = Some(tail.to_owned());
                failed.log_truncated = Some(tail.len() != log.len());
                truncated |= tail.len() != log.len();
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
}

fn log_tail(log: &str) -> &str {
    // Like split("\n").slice(-200), a trailing newline counts as an empty line.
    let start = log.rmatch_indices('\n').nth(199).map_or(0, |(i, _)| i + 1);
    let byte_limit = log.ceil_char_boundary(log.len().saturating_sub(16 * 1024));
    &log[start.max(byte_limit)..]
}
