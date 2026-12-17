//! GitLab authentication and merge request status via the configured glab CLI.
use super::forge::{ForgeAuthState, ForgeSnapshot};
use crate::services::process::run_bounded;
use std::{io, path::Path, time::Duration};

use super::snapshot::GitFacts;
use crate::services::workspace::remote::parse_git_remote_location;
use paseo_core::workspace_provisioning::{ChangeRequestCheckoutTarget, CheckoutRef};
use paseo_protocol::{
    PullRequestCheck, PullRequestCheckStatus as Check, PullRequestChecksStatus as Aggregate,
    PullRequestMergeable as Mergeable, PullRequestState, WorkspacePullRequest,
    json::{JsonObject, OptionalNullable},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::{collections::BTreeMap, fmt::Write};

pub(super) fn auth_state(program: &Path, cwd: &Path, host: &str) -> ForgeAuthState {
    match run_bounded(
        program,
        &["auth", "status", "--hostname", host],
        cwd,
        &[("GLAB_CHECK_UPDATE", "false")],
        None,
        Duration::from_secs(30),
    ) {
        Ok(output) if output.success => ForgeAuthState::Authenticated,
        Err(err)
            if matches!(
                err.kind(),
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
            ) =>
        {
            ForgeAuthState::CliMissing
        }
        _ => ForgeAuthState::Unauthenticated,
    }
}

pub(super) fn checkout_target(
    program: &Path,
    cwd: &Path,
    host: &str,
    remote: &str,
    project: &str,
    number: u64,
    supplied: Option<&str>,
) -> Result<ChangeRequestCheckoutTarget, String> {
    #[derive(Deserialize)]
    struct CheckoutMr {
        iid: u64,
        source_branch: String,
        target_branch: String,
        source_project_id: Option<u64>,
        target_project_id: Option<u64>,
    }

    let output = run_bounded(
        program,
        &[
            "mr",
            "view",
            &number.to_string(),
            "-F",
            "json",
            "--repo",
            &format!("{host}/{project}"),
        ],
        cwd,
        &[("GLAB_CHECK_UPDATE", "false")],
        None,
        Duration::from_secs(30),
    )
    .map_err(|e| format!("glab mr view failed: {e}"))?;
    if !output.success {
        return Err(match auth_state(program, cwd, host) {
            ForgeAuthState::Unauthenticated => "GitLab CLI authentication failed",
            ForgeAuthState::CliMissing => "GitLab CLI (glab) is not installed or not in PATH",
            _ => "glab mr view failed",
        }
        .into());
    }
    let mr: CheckoutMr = serde_json::from_str(&output.stdout)
        .map_err(|e| format!("Invalid GitLab merge request: {e}"))?;
    if mr.iid != number || mr.source_branch.trim().is_empty() {
        return Err("Invalid GitLab merge request".into());
    }
    let cross = mr
        .source_project_id
        .zip(mr.target_project_id)
        .is_some_and(|(source, target)| source != target);
    let head = supplied
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| mr.source_branch.trim());
    Ok(ChangeRequestCheckoutTarget {
        forge: "gitlab".into(),
        number,
        base_ref: mr.target_branch.trim().into(),
        head_ref: head.into(),
        local_branch_name: head.into(),
        head_repository_owner: None,
        head_repository: cross.then(|| "unknown repository".into()),
        is_cross_repository: cross,
        checkout_refs: [
            format!("refs/merge-requests/{number}/head"),
            format!("refs/heads/{}", mr.source_branch),
        ]
        .into_iter()
        .map(|remote_ref| CheckoutRef {
            remote_name: Some(remote.into()),
            remote_ref,
        })
        .collect(),
        push_remote_url: None,
        track_origin_head: !cross,
    })
}

struct Glab<'a> {
    program: &'a Path,
    cwd: &'a Path,
    host: &'a str,
}

impl Glab<'_> {
    fn api<T: DeserializeOwned>(&self, endpoint: &str) -> Result<T, String> {
        let mut args = vec!["api", endpoint];
        if self.host != "gitlab.com" {
            args.extend(["--hostname", self.host]);
        }
        self.json(&args)?
            .ok_or_else(|| format!("glab api {endpoint} failed"))
    }

    fn json<T: DeserializeOwned>(&self, args: &[&str]) -> Result<Option<T>, String> {
        let output = run_bounded(
            self.program,
            args,
            self.cwd,
            &[("GLAB_CHECK_UPDATE", "false")],
            None,
            Duration::from_secs(30),
        )
        .map_err(|e| format!("glab {} failed: {e}", args[0]))?;
        if !output.success {
            if matches!(args, ["mr", "list" | "view", ..]) {
                // The singular prefixes also match glab's plural diagnostics.
                let stderr = output.stderr.to_ascii_lowercase();
                if stderr.contains("no merge request") || stderr.contains("no open merge request") {
                    return Ok(None);
                }
            }
            return Err(format!("glab {} {} failed", args[0], args[1]));
        }
        serde_json::from_str(&output.stdout)
            .map(Some)
            .map_err(|e| format!("Invalid GitLab response for {}: {e}", args[1]))
    }

    fn checks(&self, project: &str, id: u64) -> Result<(Vec<PullRequestCheck>, String), String> {
        #[derive(Deserialize)]
        struct Pipeline {
            id: u64,
            status: String,
        }

        let endpoint = format!("projects/{project}/pipelines/{id}");
        std::thread::scope(|scope| {
            let metadata = scope.spawn(|| self.api::<Pipeline>(&endpoint));
            let jobs = self.jobs(&endpoint);
            let pipeline = metadata.join().map_err(|_| "pipeline request panicked")??;
            if pipeline.id != id {
                return Err("Unexpected GitLab pipeline id".into());
            }
            Ok((jobs?, pipeline.status))
        })
    }

    fn jobs(&self, endpoint: &str) -> Result<Vec<PullRequestCheck>, String> {
        let mut jobs = BTreeMap::new();
        for page in 1..=10 {
            let batch: Vec<Job> = self.api(&format!("{endpoint}/jobs?per_page=100&page={page}"))?;
            let last = batch.len() < 100;
            jobs.extend(batch.into_iter().map(|job| (job.id, job)));
            if last {
                break;
            }
        }
        Ok(jobs.into_values().map(Job::check).collect())
    }

    fn current(
        &self,
        facts: &GitFacts,
        default_branch: Option<&str>,
    ) -> Result<Option<WorkspacePullRequest>, String> {
        let (Some(local_branch), Some(target)) = (
            facts.current_branch.as_deref(),
            facts.pull_request_target.as_ref(),
        ) else {
            return Ok(None);
        };
        let head = &target.head_ref;
        let Some(mut candidates) = self.json::<Vec<Candidate>>(&[
            "mr",
            "list",
            "--all",
            "--source-branch",
            head,
            "--order",
            "updated_at",
            "--sort",
            "desc",
            "--per-page",
            "100",
            "-F",
            "json",
        ])?
        else {
            return Ok(None);
        };
        candidates.retain(|mr| mr.source_branch == *head);
        let Some(selected) = candidates
            .iter()
            .find(|mr| mr.state == "opened")
            .or_else(|| {
                candidates
                    .iter()
                    .find(|mr| mr.sha.is_some() && mr.sha == facts.head_sha)
            })
            .or_else(|| candidates.first())
        else {
            return Ok(None);
        };
        let Some(mr) =
            self.json::<MergeRequest>(&["mr", "view", &selected.iid.to_string(), "-F", "json"])?
        else {
            return Ok(None);
        };
        if mr.iid != selected.iid || mr.source_branch != *head {
            return Err("GitLab merge request changed during poll".into());
        }
        if mr.state != "opened" && default_branch == Some(local_branch) {
            return Ok(None);
        }
        let project = mr.project_path().map(encode);
        let approvals: Value = project
            .as_deref()
            .and_then(|path| {
                self.api(&format!(
                    "projects/{path}/merge_requests/{}/approvals",
                    mr.iid
                ))
                .ok()
            })
            .unwrap_or_default();
        let pipeline = &mr.head_pipeline;
        let (checks, status) = pipeline["id"]
            .as_u64()
            .and_then(|id| {
                let reference = pipeline["project_id"]
                    .as_u64()
                    .or(mr.target_project_id)
                    .map(|n| n.to_string());
                self.checks(
                    reference
                        .as_deref()
                        .or(project.as_deref())
                        .unwrap_or(":fullpath"),
                    id,
                )
                .ok()
            })
            .map(|(jobs, status)| (jobs, Some(status)))
            .unwrap_or_default();
        Ok(Some(mr.status(approvals, checks, status)))
    }
}

fn encode(input: &str) -> String {
    let mut result = String::new();
    for b in input.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            result.push(char::from(b));
        } else {
            write!(result, "%{b:02X}").unwrap();
        }
    }
    result
}

#[derive(Deserialize)]
struct Candidate {
    iid: u64,
    source_branch: String,
    state: String,
    sha: Option<String>,
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    name: String,
    stage: Option<String>,
    status: String,
    web_url: Option<String>,
    allow_failure: Option<bool>,
}

impl Job {
    fn check(self) -> PullRequestCheck {
        let optional = self.allow_failure.unwrap_or(false);
        let (status, traits) = match self.status.to_ascii_lowercase().as_str() {
            "success" | "passed" => (Check::Success, None),
            "failed" if optional => (Check::Success, Some(vec!["warning".into()])),
            "failed" => (Check::Failure, None),
            "manual" if optional => (Check::Skipped, Some(vec!["manual".into()])),
            "manual" => (
                Check::Pending,
                Some(vec!["manual".into(), "action_required".into()]),
            ),
            "skipped" => (Check::Skipped, None),
            "cancelled" | "canceled" => (Check::Cancelled, None),
            _ => (Check::Pending, None),
        };
        PullRequestCheck {
            name: self.name,
            status,
            traits,
            url: self.web_url.into(),
            workflow: self.stage,
            check_run_id: Some(self.id),
            workflow_run_id: None,
            duration: None,
            extra: JsonObject::new(),
        }
    }
}

#[derive(Deserialize)]
struct References {
    full: Option<String>,
}

#[derive(Deserialize)]
struct MergeRequest {
    references: Option<References>,
    iid: u64,
    web_url: String,
    title: String,
    state: String,
    source_branch: String,
    target_branch: String,
    sha: Option<String>,
    merged_at: Option<String>,
    draft: Option<bool>,
    work_in_progress: Option<bool>,
    has_conflicts: Option<bool>,
    detailed_merge_status: Option<String>,
    merge_status: Option<String>,
    blocking_discussions_resolved: Option<bool>,
    approvals_required: Option<u64>,
    approvals_given: Option<u64>,
    merge_when_pipeline_succeeds: Option<bool>,
    target_project_id: Option<u64>,
    #[serde(default)]
    head_pipeline: Value,
}

impl MergeRequest {
    fn project_path(&self) -> Option<&str> {
        self.references
            .as_ref()?
            .full
            .as_deref()?
            .split(['!', '#'])
            .next()
            .filter(|path| !path.is_empty())
    }

    fn status(
        self,
        approvals: Value,
        checks: Vec<PullRequestCheck>,
        pipeline_status: Option<String>,
    ) -> WorkspacePullRequest {
        let p = &self.head_pipeline;
        let aggregate = match pipeline_status
            .as_deref()
            .or_else(|| p["status"].as_str())
            .unwrap_or_default()
        {
            "passed" | "success" => Aggregate::Success,
            "failed" => Aggregate::Failure,
            "manual"
            | "created"
            | "waiting_for_resource"
            | "preparing"
            | "pending"
            | "running"
            | "canceling"
            | "scheduled" => Aggregate::Pending,
            _ => Aggregate::None,
        };
        let conflicts = self.has_conflicts.unwrap_or(false);
        let mergeable = if conflicts {
            Mergeable::Conflicting
        } else if self
            .detailed_merge_status
            .as_deref()
            .map_or(self.merge_status.as_deref() == Some("can_be_merged"), |s| {
                s == "mergeable"
            })
        {
            Mergeable::Mergeable
        } else {
            Mergeable::Unknown
        };
        let required = approvals["approvals_required"].as_u64();
        let given = approvals["approved_by"]
            .as_array()
            .map(|a| a.len() as u64)
            .or_else(|| Some(required?.saturating_sub(approvals["approvals_left"].as_u64()?)));
        let mut extra = JsonObject::new();
        let (repo_owner, repo_name) = self
            .project_path()
            .map(|path| {
                extra.insert("projectPath".into(), json!(path));
                let mut segments = path.split('/').filter(|s| !s.is_empty());
                let first = segments.next();
                (
                    first.map(str::to_owned),
                    segments.next_back().or(first).map(str::to_owned),
                )
            })
            .unwrap_or_default();
        if let Some(sha) = self.sha {
            extra.insert("headSha".into(), Value::String(sha));
        }
        extra.insert(
            "forgeSpecific".into(),
            json!({
                "forge":"gitlab", "detailedMergeStatus":self.detailed_merge_status,
                "mergeStatus":self.merge_status,"hasConflicts":conflicts,
                "blockingDiscussionsResolved":self.blocking_discussions_resolved.unwrap_or(true),
                "approvalsRequired":required.or(self.approvals_required).unwrap_or_default(),
                "approvalsGiven":given.or(self.approvals_given).unwrap_or_default(),
                "pipelineStatus":p["status"],"pipelineId":p["id"],"pipelineUrl":p["web_url"],
                "mergeWhenPipelineSucceeds":self.merge_when_pipeline_succeeds.unwrap_or(false),
            }),
        );
        WorkspacePullRequest {
            number: Some(self.iid),
            url: self.web_url,
            title: self.title,
            state: match self.state.as_str() {
                "opened" => PullRequestState::Open,
                "merged" => PullRequestState::Merged,
                _ => PullRequestState::Closed,
            },
            base_ref_name: self.target_branch,
            head_ref_name: self.source_branch,
            is_merged: self.state == "merged" || self.merged_at.is_some(),
            is_draft: Some(self.draft.or(self.work_in_progress).unwrap_or(false)),
            mergeable: Some(mergeable),
            checks: Some(checks),
            checks_status: Some(aggregate),
            review_decision: OptionalNullable::Null,
            repo_owner,
            repo_name,
            github: OptionalNullable::Missing,
            extra,
        }
    }
}

pub(super) fn poll_gitlab_status(
    program: &Path,
    cwd: &Path,
    host: &str,
    facts: &GitFacts,
) -> (ForgeSnapshot, Option<Option<String>>) {
    let auth = auth_state(program, cwd, host);
    let mut snapshot = ForgeSnapshot::new(auth, Some("gitlab".into()));
    if !snapshot.features_enabled() {
        return (snapshot, None);
    }
    let Some(location) = facts
        .remote_url
        .as_deref()
        .and_then(parse_git_remote_location)
    else {
        return (snapshot, None);
    };
    let cli = Glab { program, cwd, host };
    let project = encode(&location.path);
    let metadata = cli.api::<Value>(&format!("projects/{project}")).ok();
    let default_branch = metadata.as_ref().and_then(|v| v["default_branch"].as_str());
    match cli.current(facts, default_branch) {
        Ok(pr) => snapshot.pull_request = pr,
        Err(error) => snapshot.error = Some(error),
    }
    let parent = metadata.map(|v| {
        v["forked_from_project"]["path_with_namespace"]
            .as_str()
            .map(str::to_owned)
    });
    (snapshot, parent)
}
