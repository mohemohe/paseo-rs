//! GitLab authentication and merge request status via the configured glab CLI.
use super::forge::{ForgeAuthState, ForgeSnapshot, parse_time};
use super::requests::{Failure, Timeline, sort_timeline as sort};
use crate::services::process::run_bounded;
use std::{io, path::Path, time::Duration};

use super::snapshot::GitFacts;
use crate::services::workspace::remote::parse_git_remote_location;
use paseo_core::workspace_provisioning::{ChangeRequestCheckoutTarget, CheckoutRef};
use paseo_protocol::{
    CheckDetails, Pipeline, PipelineJob, PipelineStage, PullRequestCheck,
    PullRequestCheckStatus as Check, PullRequestChecksStatus as Aggregate,
    PullRequestMergeable as Mergeable, PullRequestState, PullRequestTimelineErrorKind as ErrorKind,
    PullRequestTimelineItem, PullRequestTimelineLocation, WorkspacePullRequest,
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
        .map(|(source, target)| source != target)
        .ok_or("Missing GitLab merge request source or target project id")?;
    let mut checkout_refs = vec![CheckoutRef {
        remote_name: Some(remote.into()),
        remote_ref: format!("refs/merge-requests/{number}/head"),
        expected_sha: None,
    }];
    if !cross {
        checkout_refs.push(CheckoutRef {
            remote_name: Some(remote.into()),
            remote_ref: format!("refs/heads/{}", mr.source_branch),
            expected_sha: None,
        });
    }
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
        checkout_refs,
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

    fn pipeline(&self, project: &str, id: u64) -> Result<(PipelineMetadata, Vec<Job>), String> {
        let endpoint = format!("projects/{project}/pipelines/{id}");
        std::thread::scope(|scope| {
            let metadata = scope.spawn(|| self.api::<PipelineMetadata>(&endpoint));
            let jobs = self.jobs(&endpoint);
            let pipeline = metadata.join().map_err(|_| "pipeline request panicked")??;
            if pipeline.id != id {
                return Err("Unexpected GitLab pipeline id".into());
            }
            Ok((pipeline, jobs?))
        })
    }

    fn jobs(&self, endpoint: &str) -> Result<Vec<Job>, String> {
        let mut jobs = BTreeMap::new();
        for page in 1..=10 {
            let batch: Vec<Job> = self.api(&format!("{endpoint}/jobs?per_page=100&page={page}"))?;
            let last = batch.len() < 100;
            jobs.extend(batch.into_iter().map(|job| (job.id, job)));
            if last {
                break;
            }
        }
        Ok(jobs.into_values().collect())
    }

    fn branch_iid(&self, head: &str, head_sha: Option<&str>) -> Result<Option<u64>, String> {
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
        candidates.retain(|mr| mr.source_branch == head);
        Ok(candidates
            .iter()
            .find(|mr| mr.state == "opened")
            .or_else(|| {
                candidates
                    .iter()
                    .find(|mr| mr.sha.is_some() && mr.sha.as_deref() == head_sha)
            })
            .or_else(|| candidates.first())
            .map(|mr| mr.iid))
    }

    fn current(
        &self,
        facts: &GitFacts,
        project_path: &str,
        default_branch: Option<&str>,
    ) -> Result<Option<WorkspacePullRequest>, String> {
        let (Some(local_branch), Some(target)) = (
            facts.current_branch.as_deref(),
            facts.pull_request_target.as_ref(),
        ) else {
            return Ok(None);
        };
        let head = &target.head_ref;
        let iid = match target.number {
            Some(iid) => iid,
            None => {
                let Some(iid) = self.branch_iid(head, facts.head_sha.as_deref())? else {
                    return Ok(None);
                };
                iid
            }
        };
        let iid_arg = iid.to_string();
        let mut args = vec!["mr", "view", &iid_arg, "-F", "json"];
        let repo;
        if target.number.is_some() {
            repo = format!("{}/{project_path}", self.host);
            args.extend(["--repo", repo.as_str()]);
        }
        let Some(mr) = self.json::<MergeRequest>(&args)? else {
            return Ok(None);
        };
        if mr.iid != iid || (target.number.is_none() && mr.source_branch != *head) {
            return Err("GitLab merge request changed during poll".into());
        }
        if mr.state != "opened" && default_branch == Some(local_branch) {
            return Ok(None);
        }
        let project = mr.source.project_path().map(encode);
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
        let (checks, status) = mr.source.head_pipeline["id"]
            .as_u64()
            .and_then(|id| self.pipeline(&mr.source.project_ref(), id).ok())
            .map(|(metadata, jobs)| {
                (
                    jobs.into_iter().map(Job::check).collect(),
                    Some(metadata.status),
                )
            })
            .unwrap_or_default();
        Ok(Some(mr.status(approvals, checks, status)))
    }
}

#[derive(Deserialize)]
struct PipelineMetadata {
    id: u64,
    status: String,
    web_url: Option<String>,
    r#ref: Option<String>,
    sha: Option<String>,
}

pub(super) fn check_details(
    program: &Path,
    cwd: &Path,
    host: &str,
    change_request_number: Option<u64>,
    check_run_id: Option<u64>,
) -> Result<CheckDetails, String> {
    #[derive(Deserialize)]
    struct PipelineMr {
        iid: u64,
        #[serde(flatten)]
        source: PipelineSource,
    }

    let glab = Glab { program, cwd, host };
    let (project, id) = if let Some(iid) = change_request_number {
        let mr = glab
            .json::<PipelineMr>(&["mr", "view", &iid.to_string(), "-F", "json"])?
            .ok_or_else(|| format!("No merge request found for !{iid}"))?;
        let id = mr.source.head_pipeline["id"]
            .as_u64()
            .ok_or_else(|| format!("No pipeline found for merge request !{}", mr.iid))?;
        (mr.source.project_ref(), id)
    } else {
        let id = check_run_id
            .ok_or("GitLab getCheckDetails requires a changeRequestNumber or checkRunId")?;
        (":fullpath".into(), id)
    };
    let (metadata, jobs) = glab.pipeline(&project, id)?;
    let name = match metadata.r#ref.as_deref() {
        Some(branch) if !branch.is_empty() => format!("Pipeline ({branch})"),
        _ => format!("Pipeline #{id}"),
    };
    let url = metadata
        .web_url
        .clone()
        .map_or(OptionalNullable::Null, OptionalNullable::Value);
    Ok(CheckDetails {
        check_run_id: id,
        workflow_run_id: OptionalNullable::Null,
        name,
        status: OptionalNullable::Null,
        conclusion: OptionalNullable::Null,
        details_url: url.clone(),
        url,
        output: OptionalNullable::Null,
        pipeline: OptionalNullable::Value(Pipeline {
            id,
            status: pipeline_status(&metadata.status).into(),
            raw_status: Some(metadata.status),
            url: metadata.web_url,
            r#ref: metadata.r#ref,
            sha: metadata.sha,
            stages: pipeline_stages(jobs)?,
        }),
        ..Default::default()
    })
}

/// Upstream `getPullRequestTimeline` of `gitlab-service.ts`: the notes people wrote.
pub(super) fn timeline(
    program: &Path,
    cwd: &Path,
    host: &str,
    iid: u64,
) -> Result<Timeline, Failure> {
    const PAGE: usize = 100;
    let glab = Glab { program, cwd, host };
    let unknown = |message: String| Failure::new(ErrorKind::Unknown, message);
    let auth = |message: String| match auth_state(program, cwd, host) {
        ForgeAuthState::Authenticated => unknown(message),
        state => Failure {
            auth: Some(state),
            ..Failure::new(ErrorKind::Forbidden, message)
        },
    };
    let mr = glab
        .json::<Value>(&["mr", "view", &iid.to_string(), "-F", "json"])
        .map_err(auth)?
        .ok_or_else(|| {
            Failure::new(
                ErrorKind::NotFound,
                format!("No merge request found for !{iid}"),
            )
        })?;
    let project = mr["references"]["full"]
        .as_str()
        .and_then(|full| full.rsplit_once('!'))
        .map(|(project, _)| project.trim())
        .filter(|project| !project.is_empty())
        .ok_or_else(|| {
            Failure::new(
                ErrorKind::NotFound,
                "GitLab merge request project path is unavailable",
            )
        })?;
    let endpoint = format!(
        "projects/{}/merge_requests/{iid}/discussions",
        encode(project)
    );
    let discussions: Vec<Value> = glab
        .api(&format!("{endpoint}?per_page={PAGE}"))
        .map_err(unknown)?;
    // glab hides the pagination headers, so ask for the first discussion after a full page.
    let truncated = discussions.len() >= PAGE
        && glab
            .api::<Vec<Value>>(&format!("{endpoint}?per_page=1&page={}", PAGE + 1))
            .map_or(true, |next| !next.is_empty());
    let web_url = mr["web_url"].as_str().unwrap_or_default();
    let mut items: Vec<_> = discussions
        .iter()
        .flat_map(|discussion| {
            let notes = discussion["notes"].as_array().into_iter().flatten();
            notes.filter_map(move |note| timeline_note(note, discussion, web_url))
        })
        .collect();
    sort(&mut items);
    Ok(Timeline { items, truncated })
}

fn timeline_note(
    note: &Value,
    discussion: &Value,
    mr_url: &str,
) -> Option<PullRequestTimelineItem> {
    if note["system"] == true {
        return None;
    }
    let text = |value: &Value| value.as_str().map(str::to_owned);
    let line = |end: &Value| {
        end["new_line"]
            .as_u64()
            .or_else(|| end["old_line"].as_u64())
    };
    let nullable =
        |value: &Value| text(value).map_or(OptionalNullable::Null, OptionalNullable::Value);
    let (author, position) = (&note["author"], &note["position"]);
    let id = note["id"].as_u64()?;
    let discussion_id = text(&discussion["id"]);
    // Only a resolvable note is unresolved: an ordinary comment is neither.
    let resolved = (note["resolvable"] == true).then(|| note["resolved"] == true);
    let location = text(&position["new_path"])
        .or_else(|| text(&position["old_path"]))
        .map(|path| PullRequestTimelineLocation {
            path,
            line: line(position),
            start_line: line(&position["line_range"]["start"])
                .filter(|start| Some(*start) != line(position)),
            thread_id: discussion_id.clone(),
            is_resolved: resolved,
            is_outdated: None,
        });
    let threaded = discussion["individual_note"].as_bool().map_or_else(
        || {
            discussion["notes"]
                .as_array()
                .is_some_and(|notes| notes.len() > 1)
        },
        |individual| !individual,
    );
    Some(PullRequestTimelineItem {
        id: id.to_string(),
        author: text(&author["username"])
            .or_else(|| text(&author["name"]))
            .unwrap_or_else(|| "unknown".to_owned()),
        author_url: nullable(&author["web_url"]),
        avatar_url: nullable(&author["avatar_url"]),
        body: text(&note["body"]).unwrap_or_default(),
        created_at: parse_time(note["created_at"].as_str()),
        url: format!("{mr_url}#note_{id}"),
        thread_id: discussion_id.filter(|_| threaded),
        thread_is_resolved: resolved.filter(|_| location.is_none()),
        location,
        ..Default::default()
    })
}

fn pipeline_status(raw: &str) -> &str {
    match raw {
        "passed" => "success",
        "cancelled" => "canceled",
        "success" | "failed" | "running" | "created" | "canceled" | "skipped" | "manual" => raw,
        "waiting_for_resource" | "preparing" | "pending" | "canceling" | "scheduled" => "pending",
        _ => "unknown",
    }
}

fn pipeline_stages(jobs: Vec<Job>) -> Result<Vec<PipelineStage>, String> {
    const PRIORITY: [&str; 8] = [
        "running", "failed", "pending", "created", "manual", "canceled", "skipped", "success",
    ];
    // Glab::jobs deduplicates and orders jobs by id. Keep first-seen stage order.
    let mut indices = BTreeMap::new();
    let mut stages = Vec::new();
    for job in jobs {
        let name = job.stage.ok_or("Missing GitLab pipeline job stage")?;
        let index = *indices.entry(name.clone()).or_insert_with(|| {
            stages.push(PipelineStage {
                name: name.clone(),
                ..Default::default()
            });
            stages.len() - 1
        });
        stages[index].jobs.push(PipelineJob {
            id: job.id,
            name: job.name,
            stage: name,
            status: pipeline_status(&job.status).into(),
            raw_status: Some(job.status),
            url: job.web_url,
            allow_failure: job.allow_failure.unwrap_or(false),
            duration_seconds: job.duration,
        });
    }
    for stage in &mut stages {
        stage.status = PRIORITY
            .into_iter()
            .find(|&status| {
                stage.jobs.iter().any(|job| match job.status.as_str() {
                    "failed" | "manual" if job.allow_failure => status == "success",
                    actual => actual == status,
                })
            })
            .unwrap_or("unknown")
            .into();
    }
    Ok(stages)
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
    duration: Option<f64>,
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
    #[serde(flatten)]
    source: PipelineSource,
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
}

#[derive(Deserialize)]
struct PipelineSource {
    references: Option<References>,
    target_project_id: Option<u64>,
    #[serde(default)]
    head_pipeline: Value,
}

impl PipelineSource {
    fn project_path(&self) -> Option<&str> {
        self.references
            .as_ref()?
            .full
            .as_deref()?
            .split(['!', '#'])
            .next()
            .filter(|path| !path.is_empty())
    }

    fn project_ref(&self) -> String {
        self.head_pipeline["project_id"]
            .as_u64()
            .or(self.target_project_id)
            .map(|id| id.to_string())
            .or_else(|| self.project_path().map(encode))
            .unwrap_or_else(|| ":fullpath".into())
    }
}

impl MergeRequest {
    fn status(
        self,
        approvals: Value,
        checks: Vec<PullRequestCheck>,
        pipeline_status: Option<String>,
    ) -> WorkspacePullRequest {
        let p = &self.source.head_pipeline;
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
            .source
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
    match cli.current(facts, &location.path, default_branch) {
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

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::services::git::snapshot::{PullRequestTarget, collect_git_facts};
    use std::{fs, os::unix::fs::PermissionsExt, process::Command};

    fn fake_glab(dir: &Path) -> std::path::PathBuf {
        let program = dir.join("glab");
        fs::write(
            &program,
            r#"#!/bin/sh
echo "$*" >> "$0.calls"
case "$1 $2" in
  "mr list") echo '[{"iid":1,"source_branch":"main","state":"opened"},{"iid":7,"source_branch":"main","state":"opened"}]' ;;
  "auth status") exit 0 ;;
  "mr view")
    if [ "$6" != "--repo" ] || [ "$7" != "gitlab.com/org/repo" ]; then
      echo '{"iid":7,"source_branch":"other","target_branch":"main","title":"Other","state":"opened","web_url":"https://gitlab.com/fork/repo/-/merge_requests/7"}'
      exit 0
    fi
    printf '{"iid":%s,"source_branch":"main","target_branch":"main","source_project_id":2,"target_project_id":1,"title":"Fix","state":"opened","web_url":"https://gitlab.com/org/repo/-/merge_requests/%s"}\n' "$3" "$3" ;;
  *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o755)).unwrap();
        program
    }

    #[test]
    fn fork_checkout_only_fetches_mr_head() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        let target = checkout_target(
            &fake_glab(cwd),
            cwd,
            "gitlab.com",
            "origin",
            "org/repo",
            7,
            None,
        )
        .unwrap();
        assert_eq!(target.checkout_refs.len(), 1);
        assert_eq!(
            target.checkout_refs[0].remote_ref,
            "refs/merge-requests/7/head"
        );
    }

    #[test]
    fn recorded_iid_skips_same_named_forks_and_scopes_view_to_origin() {
        let dir = tempfile::tempdir().unwrap();
        let cwd = dir.path();
        for args in [
            ["init", "-q", "-b", "main"],
            ["remote", "add", "origin", "https://gitlab.com/org/repo.git"],
            ["remote", "add", "fork", "https://gitlab.com/fork/repo.git"],
        ] {
            assert!(
                Command::new("git")
                    .args(args)
                    .current_dir(cwd)
                    .status()
                    .unwrap()
                    .success()
            );
        }
        let mut facts = collect_git_facts(cwd, cwd).unwrap();
        facts.current_branch = Some("main".into());
        facts.pull_request_target = Some(PullRequestTarget {
            head_ref: "main".into(),
            owner: None,
            number: Some(7),
        });
        let (snapshot, _) = poll_gitlab_status(&fake_glab(cwd), cwd, "gitlab.com", &facts);
        let mr = snapshot.pull_request.unwrap();
        assert_eq!(mr.number, Some(7));
        assert_eq!(mr.url, "https://gitlab.com/org/repo/-/merge_requests/7");
        assert_eq!(
            fs::read_to_string(cwd.join("glab.calls"))
                .unwrap()
                .lines()
                .filter(|line| line.starts_with("mr "))
                .collect::<Vec<_>>(),
            ["mr view 7 -F json --repo gitlab.com/org/repo"]
        );
    }
}

pub(super) fn mr_write(
    program: &Path,
    cwd: &Path,
    host: &str,
    args: &[&str],
) -> Result<String, String> {
    let output = run_bounded(
        program,
        args,
        cwd,
        &[("GLAB_CHECK_UPDATE", "false"), ("GITLAB_HOST", host)],
        None,
        Duration::from_secs(120),
    )
    .map_err(|e| format!("glab mr {} failed: {e}", args[1]))?;
    if !output.success {
        return Err(format!(
            "glab mr {} failed: {}",
            args[1],
            output.stderr.trim()
        ));
    }
    Ok(output.stdout)
}
