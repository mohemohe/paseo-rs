//! GitHub issue and PR search, pull-request and CI status through the `gh` CLI.
//!
//! Ported from upstream v0.20.3 `services/github-service.ts`
//! (`isAuthenticated`, `loadCurrentPullRequestView`,
//! `resolveCurrentPullRequestView`, `toCurrentPullRequestStatus`,
//! `parseStatusCheckRollup`), `services/forge-service.ts`
//! (`computeChecksStatus`, `isOnDefaultBranch`) and
//! `server/workspace-git-service.ts` (`loadForgeSnapshot`). Every function here
//! blocks and must run on the blocking pool.
use std::io;
use std::path::Path;
use std::time::Duration;

use paseo_protocol::json::{JsonObject, OptionalNullable, RequiredNullable};
use paseo_protocol::{
    ForgeSearchItem, ForgeSearchItemKind, ForgeSearchKind, ForgeSearchRequest, PullRequestCheck,
    PullRequestCheckStatus, PullRequestChecksStatus, PullRequestMergeable,
    PullRequestReviewDecision, PullRequestState, WorkspacePullRequest,
};
use serde_json::Value;

use super::snapshot::GitFacts;
use crate::services::process::{CommandOutput, run_bounded};
use crate::services::workspace::remote::parse_git_remote_location;

/// Upstream `CURRENT_PR_STATUS_BASE_FIELDS`.
const CURRENT_PR_STATUS_BASE_FIELDS: &str = "number,url,title,state,isDraft,baseRefName,headRefName,headRefOid,updatedAt,mergedAt,reviewDecision,mergeable,headRepositoryOwner";
const GH_TIMEOUT: Duration = Duration::from_secs(30);
/// Upstream `FORK_PR_VIEW_LIMIT`.
const FORK_PR_VIEW_LIMIT: usize = 3;
/// Upstream `FORK_PR_PAGE_SIZE`.
const FORK_PR_PAGE_SIZE: &str = "100";
const GH_ENV: [(&str, &str); 3] = [
    ("GH_PROMPT_DISABLED", "1"),
    ("GH_NO_UPDATE_NOTIFIER", "1"),
    ("NO_COLOR", "1"),
];
/// Upstream `forge-manifest.ts` GitHub `cloudHosts`.
const GITHUB_CLOUD_HOSTS: [&str; 2] = ["github.com", "ssh.github.com"];

/// Upstream `ForgeAuthState`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ForgeAuthState {
    Authenticated,
    Unauthenticated,
    CliMissing,
    NoRemote,
}

impl ForgeAuthState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Authenticated => "authenticated",
            Self::Unauthenticated => "unauthenticated",
            Self::CliMissing => "cli_missing",
            Self::NoRemote => "no_remote",
        }
    }
}

/// The forge half of upstream's `WorkspaceGitRuntimeSnapshot`.
#[derive(Clone, Debug, PartialEq)]
pub(crate) struct ForgeSnapshot {
    pub(crate) auth_state: ForgeAuthState,
    /// The forge id (`github`) or, for an unresolved remote, its host.
    pub(crate) forge: Option<String>,
    pub(crate) pull_request: Option<WorkspacePullRequest>,
    pub(crate) error: Option<String>,
}

impl ForgeSnapshot {
    pub(crate) fn new(auth_state: ForgeAuthState, forge: Option<String>) -> Self {
        Self {
            auth_state,
            forge,
            pull_request: None,
            error: None,
        }
    }

    /// Upstream `featuresEnabled`: only an authenticated forge CLI.
    pub(crate) fn features_enabled(&self) -> bool {
        self.auth_state == ForgeAuthState::Authenticated
    }

    /// No forge for this checkout.
    pub(crate) fn unavailable() -> Self {
        Self::new(ForgeAuthState::NoRemote, None)
    }
}

/// How a checkout's origin remote maps to a forge.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ForgeTarget {
    /// No origin remote, or one the remote parser rejects.
    None,
    /// A host no supported forge claims.
    Unresolved {
        host: String,
    },
    Gitea {
        web_host: String,
        brand: &'static str,
    },
    GitLab {
        web_host: String,
    },
    GitHub {
        web_host: String,
    },
}

/// Upstream forge resolution for a remote URL.
pub(crate) fn forge_target(remote_url: Option<&str>) -> ForgeTarget {
    let Some(location) = remote_url.and_then(parse_git_remote_location) else {
        return ForgeTarget::None;
    };
    direct_target(location.host)
}

pub(super) fn direct_target(host: String) -> ForgeTarget {
    if host == "gitea.com" || host == "codeberg.org" {
        ForgeTarget::Gitea {
            brand: if host == "codeberg.org" {
                "codeberg"
            } else {
                "gitea"
            },
            web_host: host,
        }
    } else if host == "gitlab.com" {
        ForgeTarget::GitLab { web_host: host }
    } else if GITHUB_CLOUD_HOSTS.contains(&host.as_str()) {
        // Upstream `forgeWebHost`: a cloud SSH alias maps to the web host.
        ForgeTarget::GitHub {
            web_host: GITHUB_CLOUD_HOSTS[0].to_owned(),
        }
    } else {
        ForgeTarget::Unresolved { host }
    }
}

/// A failed `gh` invocation.
#[derive(Debug)]
pub(crate) enum GhError {
    Missing,
    Command { stderr: String, message: String },
}

impl GhError {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::Missing => "GitHub CLI (gh) is not installed".to_owned(),
            Self::Command { message, .. } => message.clone(),
        }
    }

    pub(super) fn is_auth_failure(&self) -> bool {
        [
            "gh auth login",
            "not logged into any github hosts",
            "authentication failed",
            "authentication required",
            "bad credentials",
            "http 401",
        ]
        .iter()
        .any(|s| self.stderr_contains(s))
    }

    /// What gh printed, or else how it failed.
    pub(super) fn detail(&self) -> String {
        match self {
            Self::Command { stderr, .. } if !stderr.is_empty() => stderr.clone(),
            _ => self.message(),
        }
    }

    fn stderr_contains(&self, needle: &str) -> bool {
        matches!(self, Self::Command { stderr, .. } if stderr.to_lowercase().contains(needle))
    }
}

/// Runs `gh` in one checkout.
pub(crate) struct GhCli<'a> {
    pub host: &'a str,
    pub(crate) program: &'a Path,
    pub(crate) cwd: &'a Path,
}

impl GhCli<'_> {
    pub(super) fn run(&self, args: &[&str]) -> Result<String, GhError> {
        command_result(args, self.output(args)?)
    }

    fn output(&self, args: &[&str]) -> Result<CommandOutput, GhError> {
        let mut env = GH_ENV.to_vec();
        env.push(("GH_HOST", self.host));
        run_bounded(self.program, args, self.cwd, &env, None, GH_TIMEOUT).map_err(|error| {
            match error.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => GhError::Missing,
                _ => GhError::Command {
                    stderr: String::new(),
                    message: format!("{} failed: {error}", gh_command(args)),
                },
            }
        })
    }

    /// GraphQL can return usable aliases on stdout even when gh exits nonzero.
    pub(super) fn graphql(&self, document: &str) -> Option<Value> {
        let field = format!("query={document}");
        let mut args = vec!["api", "graphql", "-f", &field];
        if self.host != GITHUB_CLOUD_HOSTS[0] {
            args.extend(["--hostname", self.host]);
        }
        let output = self.output(&args).ok()?;
        serde_json::from_str(&output.stdout).ok()
    }

    pub(super) fn reference_repository(&self, repo: &str) -> Result<Option<String>, ()> {
        let stdout = self
            .run(&["repo", "view", repo, "--json", "parent"])
            .map_err(|_| ())?;
        let value: Value = serde_json::from_str(&stdout).map_err(|_| ())?;
        match value.get("parent") {
            Some(Value::Null) => Ok(None),
            Some(parent) => {
                let login = parent
                    .pointer("/owner/login")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or(())?;
                let name = parent
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.is_empty())
                    .ok_or(())?;
                Ok(Some(format!("{login}/{name}")))
            }
            None => Err(()),
        }
    }

    /// Upstream `isAuthenticated`: `gh api --hostname <host> --silent user`.
    pub(crate) fn auth_state(&self) -> ForgeAuthState {
        match self.run(&["api", "--hostname", self.host, "--silent", "user"]) {
            Ok(_) => ForgeAuthState::Authenticated,
            Err(GhError::Missing) => ForgeAuthState::CliMissing,
            // Upstream maps every non-missing auth probe failure to a login problem.
            Err(GhError::Command { .. }) => ForgeAuthState::Unauthenticated,
        }
    }
}

/// Upstream accepts a pasted GitHub issue or PR URL as a number search.
/// Other queries (including whitespace and the empty string) pass through.
fn search_query(query: &str) -> &str {
    let Some((scheme, path)) = query.trim().split_once("://") else {
        return query;
    };
    let mut parts = path.splitn(5, '/');
    let (Some(host), Some(owner), Some(repo), Some(route), Some(rest)) = (
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
        parts.next(),
    ) else {
        return query;
    };
    let number = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if (scheme.eq_ignore_ascii_case("https") || scheme.eq_ignore_ascii_case("http"))
        && host.eq_ignore_ascii_case("github.com")
        && [owner, repo]
            .iter()
            .all(|v| !v.is_empty() && !v.contains(char::is_whitespace))
        && (route.eq_ignore_ascii_case("pull") || route.eq_ignore_ascii_case("issues"))
        && !number.is_empty()
        && number.bytes().all(|b| b.is_ascii_digit())
    {
        number
    } else {
        query
    }
}

impl GhCli<'_> {
    pub(crate) fn search(
        &self,
        request: &ForgeSearchRequest,
    ) -> (ForgeAuthState, Vec<ForgeSearchItem>) {
        use ForgeSearchKind as K;
        let kinds = request
            .kinds
            .as_deref()
            .unwrap_or(&[K::Issue, K::ChangeRequest]);
        let query = search_query(&request.query);
        let limit = request.limit.unwrap_or(20).to_string();
        let mut items = Vec::new();
        let results = std::thread::scope(|scope| {
            let mut tasks = Vec::new();
            for kind in [
                ForgeSearchItemKind::Issue,
                ForgeSearchItemKind::ChangeRequest,
            ] {
                let issue = kind == ForgeSearchItemKind::Issue;
                if !kinds
                    .iter()
                    .any(|k| matches!(k, K::Issue | K::GithubIssue) == issue)
                {
                    continue;
                }
                let (command, fields) = if issue {
                    ("issue", "number,title,url,state,body,labels,updatedAt")
                } else {
                    (
                        "pr",
                        "number,title,url,state,body,labels,baseRefName,headRefName,updatedAt",
                    )
                };
                let limit = limit.as_str();
                tasks.push((
                    kind,
                    scope.spawn(move || {
                        self.run(&[
                            command, "list", "--search", query, "--json", fields, "--limit", limit,
                        ])
                    }),
                ));
            }
            tasks
                .into_iter()
                .map(|(kind, task)| (kind, task.join().expect("gh list worker")))
                .collect::<Vec<_>>()
        });
        // Only unanimous auth/CLI failures disable search, including for enterprise checkouts.
        if !results.is_empty()
            && results.iter().all(|(_, result)| match result {
                Err(GhError::Missing) => true,
                Err(error) => error.is_auth_failure(),
                Ok(_) => false,
            })
        {
            let auth = if results
                .iter()
                .any(|(_, result)| matches!(result, Err(GhError::Missing)))
            {
                ForgeAuthState::CliMissing
            } else {
                ForgeAuthState::Unauthenticated
            };
            return (auth, items);
        }
        for (kind, result) in results {
            let issue = kind == ForgeSearchItemKind::Issue;
            let Ok(stdout) = result else { continue };
            let Ok(rows) = serde_json::from_str::<Vec<Value>>(&stdout) else {
                continue;
            };
            for row in rows {
                let Some(number) = row["number"].as_u64() else {
                    continue;
                };
                let field = |key| string_field(&row, key).unwrap_or_default();
                let branch = |key| {
                    if issue {
                        OptionalNullable::Null
                    } else {
                        OptionalNullable::Value(field(key))
                    }
                };
                items.push(ForgeSearchItem {
                    kind,
                    forge: Some("github".into()),
                    number,
                    title: field("title"),
                    url: field("url"),
                    state: field("state"),
                    body: RequiredNullable::from(string_field(&row, "body")),
                    labels: row["labels"]
                        .as_array()
                        .into_iter()
                        .flatten()
                        .filter_map(|label| string_field(label, "name"))
                        .filter(|name| !name.is_empty())
                        .collect(),
                    project_path: None,
                    base_ref_name: branch("baseRefName"),
                    head_ref_name: branch("headRefName"),
                    updated_at: Some(field("updatedAt")),
                });
            }
        }
        items.sort_by_cached_key(|item| std::cmp::Reverse(parse_time(item.updated_at.as_deref())));
        (ForgeAuthState::Authenticated, items)
    }
}

fn gh_command(args: &[&str]) -> &'static str {
    match args {
        ["api", ..] => "gh api",
        ["issue", "list", ..] => "gh issue list",
        ["pr", "create", ..] => "gh pr create",
        ["pr", "list", ..] => "gh pr list",
        ["pr", "merge", ..] => "gh pr merge",
        ["pr", "view", ..] => "gh pr view",
        ["repo", "set-default", ..] => "gh repo set-default",
        ["repo", "view", ..] => "gh repo view",
        _ => "gh",
    }
}

fn command_result(args: &[&str], output: CommandOutput) -> Result<String, GhError> {
    if output.success {
        return Ok(output.stdout);
    }
    let stderr = output.stderr.trim().to_owned();
    Err(GhError::Command {
        message: format!(
            "{} failed (exit code: {})",
            gh_command(args),
            output
                .code
                .map_or_else(|| "none".to_owned(), |code| code.to_string()),
        ),
        stderr,
    })
}

/// Upstream `loadForgeSnapshot` for a checkout whose origin is on GitHub, after
/// a successful auth probe.
pub(crate) fn load_github_pull_request(
    gh: &GhCli<'_>,
    facts: &GitFacts,
    now_ms: i64,
) -> ForgeSnapshot {
    let forge = Some("github".to_owned());
    let Some(current_branch) = facts.current_branch.clone() else {
        // Upstream `getPullRequestStatusUncached`: no branch, nothing to look up.
        return ForgeSnapshot::new(ForgeAuthState::NoRemote, forge);
    };
    let target = facts.pull_request_target.as_ref();
    let lookup = Lookup {
        origin: facts.remote_url.as_deref().and_then(origin_repo),
        head_ref: target.map_or_else(|| current_branch.clone(), |t| t.head_ref.clone()),
        owner: target.and_then(|t| t.owner.clone()),
        number: target.and_then(|t| t.number),
        current_branch,
        head_sha: facts.head_sha.clone(),
    };
    match current_pull_request(gh, &lookup, now_ms) {
        Ok(mut pull_request) => {
            if let Some(pr) = &mut pull_request {
                load_merge_facts(gh, pr);
            }
            ForgeSnapshot {
                auth_state: ForgeAuthState::Authenticated,
                forge,
                pull_request,
                error: None,
            }
        }
        Err(error) => ForgeSnapshot {
            auth_state: ForgeAuthState::Authenticated,
            forge,
            pull_request: None,
            error: Some(error.message()),
        },
    }
}

pub(super) const POLICY_FIELDS: &str = "autoMergeAllowed mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed viewerDefaultMergeMethod";
pub(super) const MERGE_FIELDS: &str = r#"
  mergeStateStatus autoMergeRequest { enabledAt mergeMethod enabledBy { login } }
  viewerCanEnableAutoMerge viewerCanDisableAutoMerge viewerCanMergeAsAdmin
  viewerCanUpdateBranch isMergeQueueEnabled isInMergeQueue"#;

/// The gh CLI PR view lacks the viewer permissions. A failed follow-up
/// query must still leave the original PR available.
fn load_merge_facts(gh: &GhCli<'_>, pr: &mut WorkspacePullRequest) {
    let (Some(owner), Some(name), Some(number)) = (&pr.repo_owner, &pr.repo_name, pr.number) else {
        return;
    };
    let query = format!(
        "query PaseoPullRequestStatusFacts {{ repository(owner: {}, name: {}) {{
            {POLICY_FIELDS}
            pullRequest(number: {number}) {{ {MERGE_FIELDS} }}
        }} }}",
        serde_json::json!(owner),
        serde_json::json!(name)
    );
    if let Some(response) = gh.graphql(&query) {
        apply_merge_response(pr, &response);
    }
}

fn apply_merge_response(pr: &mut WorkspacePullRequest, response: &Value) {
    let repo = &response["data"]["repository"];
    if repo["pullRequest"].is_object() {
        attach_merge_facts(pr, repo, &repo["pullRequest"]);
    }
}

fn attach_merge_facts(pr: &mut WorkspacePullRequest, repo: &Value, node: &Value) {
    use paseo_protocol::{
        CheckoutPrAutoMergeRequest, CheckoutPrGithubStatus, CheckoutPrRepositoryPolicy,
    };

    let request = &node["autoMergeRequest"];
    let facts = CheckoutPrGithubStatus {
        merge_state_status: string_field(node, "mergeStateStatus"),
        auto_merge_request: request.is_object().then(|| CheckoutPrAutoMergeRequest {
            enabled_at: string_field(request, "enabledAt"),
            merge_method: string_field(request, "mergeMethod"),
            enabled_by: string_field(&request["enabledBy"], "login"),
        }),
        viewer_can_enable_auto_merge: node["viewerCanEnableAutoMerge"] == true,
        viewer_can_disable_auto_merge: node["viewerCanDisableAutoMerge"] == true,
        viewer_can_merge_as_admin: node["viewerCanMergeAsAdmin"] == true,
        viewer_can_update_branch: node["viewerCanUpdateBranch"] == true,
        is_merge_queue_enabled: node["isMergeQueueEnabled"] == true,
        is_in_merge_queue: node["isInMergeQueue"] == true,
        repository: CheckoutPrRepositoryPolicy {
            auto_merge_allowed: repo["autoMergeAllowed"] == true,
            merge_commit_allowed: repo["mergeCommitAllowed"] == true,
            squash_merge_allowed: repo["squashMergeAllowed"] == true,
            rebase_merge_allowed: repo["rebaseMergeAllowed"] == true,
            viewer_default_merge_method: string_field(repo, "viewerDefaultMergeMethod"),
        },
    };
    let mut envelope = serde_json::json!(facts);
    envelope["forge"] = Value::from("github");
    pr.extra.insert("forgeSpecific".into(), envelope);
}

pub(super) fn origin_repo(url: &str) -> Option<String> {
    let path = parse_git_remote_location(url)?.path;
    repo_pair(path)
}

pub(super) fn gitea_repo(url: &str) -> Option<String> {
    let path = parse_git_remote_location(url)?.path;
    let mut parts = path.rsplitn(3, '/');
    let name = parts.next()?;
    let owner = parts.next()?;
    repo_pair(format!("{owner}/{name}"))
}

fn repo_pair(path: String) -> Option<String> {
    let (owner, name) = path.split_once('/')?;
    (!owner.is_empty() && !owner.starts_with('-') && !name.is_empty() && !name.contains('/'))
        .then_some(path)
}

struct Lookup {
    origin: Option<String>,
    owner: Option<String>,
    number: Option<u64>,
    head_ref: String,
    current_branch: String,
    head_sha: Option<String>,
}

struct Candidate {
    status: WorkspacePullRequest,
    updated_at: String,
    head_sha: Option<String>,
    head_repository_owner: Option<String>,
}

#[derive(Default)]
struct RepoView {
    owner: Option<String>,
    parent: Option<String>,
    default_branch: Option<String>,
}

/// Upstream `loadCurrentPullRequestView`.
fn current_pull_request(
    gh: &GhCli<'_>,
    lookup: &Lookup,
    now_ms: i64,
) -> Result<Option<WorkspacePullRequest>, GhError> {
    let mut repo: Option<RepoView> = None;
    let status = resolve_current_pull_request(gh, lookup, now_ms, &mut repo)?;
    let Some(status) = status else {
        return Ok(None);
    };
    if status.state == PullRequestState::Open {
        return Ok(Some(status));
    }
    let repo = match repo {
        Some(repo) => repo,
        None => read_repo_view(gh, lookup.origin.as_deref())?,
    };
    // A closed or merged pull request of the default branch is stale history.
    if repo.default_branch.as_deref() == Some(lookup.current_branch.as_str()) {
        return Ok(None);
    }
    Ok(Some(status))
}

/// Upstream `resolveCurrentPullRequestView`.
fn resolve_current_pull_request(
    gh: &GhCli<'_>,
    lookup: &Lookup,
    now_ms: i64,
    repo: &mut Option<RepoView>,
) -> Result<Option<WorkspacePullRequest>, GhError> {
    let number = lookup.number.map(|n| n.to_string());
    let mut args = vec!["pr", "view"];
    if let Some(number) = &number {
        args.push(number);
    }
    let view = match run_status_command(gh, &args) {
        Ok(stdout) => parse_candidate(&stdout, &lookup.head_ref, now_ms),
        Err(error) if error.stderr_contains("no pull requests found") => None,
        Err(error) => return Err(error),
    };
    let view_match = view.and_then(|candidate| {
        pick_candidate(
            vec![candidate],
            &lookup.head_ref,
            lookup.head_sha.as_deref(),
            lookup.owner.as_deref(),
        )
    });
    if let Some(number) = lookup.number {
        return Ok(view_match
            .filter(|c| c.status.number == Some(number))
            .map(|c| c.status));
    }
    if view_match
        .as_ref()
        .is_some_and(|candidate| candidate.status.state == PullRequestState::Open)
    {
        return Ok(view_match.map(|candidate| candidate.status));
    }

    if let Some(owner) = lookup.owner.as_deref() {
        let candidates = list_candidates(gh, lookup, now_ms)?;
        return Ok(pick_candidate(
            candidates.into_iter().chain(view_match).collect(),
            &lookup.head_ref,
            lookup.head_sha.as_deref(),
            Some(owner),
        )
        .map(|c| c.status));
    }
    let view_repo = read_repo_view(gh, lookup.origin.as_deref())?;
    let Some(fork_owner) = view_repo.owner.clone() else {
        *repo = Some(view_repo);
        return Ok(view_match.map(|candidate| candidate.status));
    };
    let parent = view_repo.parent.clone();
    *repo = Some(view_repo);
    if let Some(parent) = parent {
        return resolve_fork_pull_request(gh, lookup, &fork_owner, &parent, view_match, now_ms);
    }
    let mut candidates = list_candidates(gh, lookup, now_ms)?;
    if let Some(view_match) = view_match {
        candidates.push(view_match);
    }
    Ok(pick_candidate(
        candidates,
        &lookup.head_ref,
        lookup.head_sha.as_deref(),
        Some(&fork_owner),
    )
    .map(|candidate| candidate.status))
}

/// Upstream `resolveForkPullRequestView`: a fork's pull request lives in its
/// parent repository, where `gh pr list --head <branch>` cannot tell it apart
/// from other forks' pull requests on the same branch name (cli/cli#10945).
/// The REST pulls endpoint takes the head repository, so it names the
/// candidates and `gh pr view <number> --repo <parent>` reads each one.
fn resolve_fork_pull_request(
    gh: &GhCli<'_>,
    lookup: &Lookup,
    fork_owner: &str,
    parent: &str,
    view_match: Option<Candidate>,
    now_ms: i64,
) -> Result<Option<WorkspacePullRequest>, GhError> {
    let numbers = list_fork_pull_request_numbers(gh, lookup, fork_owner, parent)?;
    let mut candidates = Vec::new();
    for number in numbers {
        let number = number.to_string();
        let view = match run_status_command(gh, &["pr", "view", &number, "--repo", parent]) {
            Ok(stdout) => parse_candidate(&stdout, &lookup.head_ref, now_ms),
            Err(error) if error.stderr_contains("no pull requests found") => None,
            Err(error) => return Err(error),
        };
        if let Some(candidate) = view
            && candidate
                .head_repository_owner
                .as_deref()
                .is_some_and(|login| login.eq_ignore_ascii_case(fork_owner))
        {
            candidates.push(candidate);
        }
    }
    candidates.extend(view_match);
    Ok(pick_candidate(
        candidates,
        &lookup.head_ref,
        lookup.head_sha.as_deref(),
        None,
    )
    .map(|candidate| candidate.status))
}

/// Upstream `listForkPullRequestNumbers`: the fork branch's pull requests,
/// those carrying the checkout's head commit first, at most
/// [`FORK_PR_VIEW_LIMIT`].
fn list_fork_pull_request_numbers(
    gh: &GhCli<'_>,
    lookup: &Lookup,
    fork_owner: &str,
    parent: &str,
) -> Result<Vec<u64>, GhError> {
    let query = form_urlencode(&[
        ("state", "all"),
        ("per_page", FORK_PR_PAGE_SIZE),
        ("head", &format!("{fork_owner}:{}", lookup.head_ref)),
    ]);
    let endpoint = format!("repos/{parent}/pulls?{query}");
    let stdout = if gh.host == "github.com" {
        gh.run(&["api", &endpoint])?
    } else {
        gh.run(&["api", "--hostname", gh.host, &endpoint])?
    };
    let refs = match serde_json::from_str::<Value>(if stdout.trim().is_empty() {
        "[]"
    } else {
        &stdout
    }) {
        Ok(Value::Array(refs)) => refs,
        Ok(_) => Vec::new(),
        Err(error) => {
            return Err(GhError::Command {
                stderr: String::new(),
                message: format!("gh api {endpoint} returned invalid JSON: {error}"),
            });
        }
    };
    let refs: Vec<(u64, bool)> = refs
        .iter()
        .filter_map(|item| {
            let number = item.get("number").and_then(Value::as_u64)?;
            let sha = item
                .get("head")
                .and_then(|head| head.get("sha"))
                .and_then(Value::as_str);
            let carries_head = lookup.head_sha.is_some() && sha == lookup.head_sha.as_deref();
            Some((number, carries_head))
        })
        .collect();
    Ok(refs
        .iter()
        .filter(|(_, carries_head)| *carries_head)
        .chain(refs.iter().filter(|(_, carries_head)| !*carries_head))
        .take(FORK_PR_VIEW_LIMIT)
        .map(|(number, _)| *number)
        .collect())
}

/// `URLSearchParams.toString()`: `application/x-www-form-urlencoded`.
fn form_urlencode(pairs: &[(&str, &str)]) -> String {
    fn encode(value: &str) -> String {
        let mut encoded = String::new();
        for byte in value.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'*' | b'-' | b'.' | b'_' => {
                    encoded.push(char::from(byte));
                }
                b' ' => encoded.push('+'),
                _ => encoded.push_str(&format!("%{byte:02X}")),
            }
        }
        encoded
    }
    pairs
        .iter()
        .map(|(key, value)| format!("{}={}", encode(key), encode(value)))
        .collect::<Vec<_>>()
        .join("&")
}

/// Upstream `runCurrentPullRequestStatusCommand`: with `statusCheckRollup`,
/// retried without it when the token may not read checks.
fn run_status_command(gh: &GhCli<'_>, args: &[&str]) -> Result<String, GhError> {
    let fields = format!("{CURRENT_PR_STATUS_BASE_FIELDS},statusCheckRollup");
    let mut full: Vec<&str> = args.to_vec();
    full.extend(["--json", fields.as_str()]);
    match gh.run(&full) {
        Err(error) if error.stderr_contains("statuscheckrollup") => {
            let mut base: Vec<&str> = args.to_vec();
            base.extend(["--json", CURRENT_PR_STATUS_BASE_FIELDS]);
            gh.run(&base)
        }
        result => result,
    }
}

/// Upstream `listCurrentPullRequestCandidates`.
fn list_candidates(
    gh: &GhCli<'_>,
    lookup: &Lookup,
    now_ms: i64,
) -> Result<Vec<Candidate>, GhError> {
    let args = [
        "pr",
        "list",
        "--state",
        "all",
        "--head",
        lookup.head_ref.as_str(),
        "--limit",
        "10",
    ];
    let stdout = match run_status_command(gh, &args) {
        Ok(stdout) => stdout,
        Err(error) if error.stderr_contains("no pull requests found") => return Ok(Vec::new()),
        Err(error) => return Err(error),
    };
    let items = match serde_json::from_str::<Value>(if stdout.trim().is_empty() {
        "[]"
    } else {
        &stdout
    }) {
        Ok(Value::Array(items)) => items,
        Ok(_) => Vec::new(),
        Err(error) => {
            return Err(GhError::Command {
                stderr: String::new(),
                message: format!("gh pr list returned invalid JSON: {error}"),
            });
        }
    };
    Ok(items
        .iter()
        .filter_map(|item| to_candidate(item, &lookup.head_ref, now_ms))
        .collect())
}

/// Upstream `readGitHubRepoView` / `getGitHubRepoView`: a failure that is not a
/// missing CLI degrades to an empty view.
fn read_repo_view(gh: &GhCli<'_>, repo: Option<&str>) -> Result<RepoView, GhError> {
    let Some(repo) = repo else {
        return Ok(RepoView::default());
    };
    let args = [
        "repo",
        "view",
        repo,
        "--json",
        "owner,name,parent,defaultBranchRef",
    ];
    let stdout = match gh.run(&args) {
        Ok(stdout) => stdout,
        Err(GhError::Missing) => return Err(GhError::Missing),
        Err(GhError::Command { .. }) => return Ok(RepoView::default()),
    };
    let Ok(value) = serde_json::from_str::<Value>(&stdout) else {
        return Ok(RepoView::default());
    };
    let login = |value: Option<&Value>| {
        value
            .and_then(|owner| owner.get("login"))
            .and_then(Value::as_str)
            .filter(|login| !login.is_empty())
            .map(str::to_owned)
    };
    let parent = value.get("parent").filter(|parent| !parent.is_null());
    let parent = parent.and_then(|parent| {
        let owner = login(parent.get("owner"))?;
        let name = parent.get("name").and_then(Value::as_str)?;
        Some(format!("{owner}/{name}"))
    });
    Ok(RepoView {
        owner: login(value.get("owner")),
        parent,
        default_branch: value
            .get("defaultBranchRef")
            .and_then(|branch| branch.get("name"))
            .and_then(Value::as_str)
            .map(str::to_owned),
    })
}

/// Same branch, owner and SHA preference as the legacy lookup.
pub(super) fn select_batch_pr(
    repo: &Value,
    nodes: &[Value],
    head_ref: &str,
    head_sha: Option<&str>,
    owner: &str,
    now_ms: i64,
) -> Option<WorkspacePullRequest> {
    let candidates = nodes
        .iter()
        .filter_map(|item| {
            let mut candidate = to_candidate(item, head_ref, now_ms)?;
            attach_merge_facts(&mut candidate.status, repo, item);
            Some(candidate)
        })
        .collect();
    pick_candidate(candidates, head_ref, head_sha, Some(owner)).map(|candidate| candidate.status)
}

fn parse_candidate(stdout: &str, fallback_head_ref: &str, now_ms: i64) -> Option<Candidate> {
    let value: Value = serde_json::from_str(if stdout.trim().is_empty() {
        "{}"
    } else {
        stdout
    })
    .ok()?;
    to_candidate(&value, fallback_head_ref, now_ms)
}

/// Upstream `toCurrentPullRequestCandidate`.
fn to_candidate(item: &Value, fallback_head_ref: &str, now_ms: i64) -> Option<Candidate> {
    let status = to_pull_request_status(item, fallback_head_ref, now_ms)?;
    Some(Candidate {
        updated_at: string_field(item, "updatedAt").unwrap_or_default(),
        head_sha: string_field(item, "headRefOid").filter(|sha| !sha.is_empty()),
        head_repository_owner: item
            .get("headRepositoryOwner")
            .and_then(|owner| owner.get("login"))
            .and_then(Value::as_str)
            .filter(|login| !login.is_empty())
            .map(str::to_owned),
        status,
    })
}

fn string_field(item: &Value, key: &str) -> Option<String> {
    item.get(key).and_then(Value::as_str).map(str::to_owned)
}

/// Upstream `toCurrentPullRequestStatus`.
pub(crate) fn to_pull_request_status(
    item: &Value,
    fallback_head_ref: &str,
    now_ms: i64,
) -> Option<WorkspacePullRequest> {
    let url = string_field(item, "url").unwrap_or_default();
    let title = string_field(item, "title").unwrap_or_default();
    if url.is_empty() || title.is_empty() {
        return None;
    }
    let merged_at = string_field(item, "mergedAt").filter(|value| !value.trim().is_empty());
    let raw_state = string_field(item, "state").unwrap_or_default();
    let state = if merged_at.is_some() {
        "merged".to_owned()
    } else {
        raw_state.trim().to_lowercase()
    };
    let repo = parse_pull_request_repo(&url);
    let checks = parse_status_check_rollup(item.get("statusCheckRollup"), now_ms);
    let checks_status = compute_checks_status(&checks);
    let head_ref_name = string_field(item, "headRefName")
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| fallback_head_ref.to_owned());
    let mut extra = JsonObject::new();
    if let Some(sha) = string_field(item, "headRefOid").filter(|sha| !sha.is_empty()) {
        extra.insert("headSha".to_owned(), Value::String(sha));
    }
    Some(WorkspacePullRequest {
        number: item.get("number").and_then(Value::as_u64),
        url,
        title,
        state: PullRequestState::from_wire(&state),
        base_ref_name: string_field(item, "baseRefName").unwrap_or_default(),
        head_ref_name,
        is_merged: merged_at.is_some(),
        is_draft: Some(
            item.get("isDraft")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        ),
        mergeable: Some(match item.get("mergeable").and_then(Value::as_str) {
            Some("MERGEABLE") => PullRequestMergeable::Mergeable,
            Some("CONFLICTING") => PullRequestMergeable::Conflicting,
            _ => PullRequestMergeable::Unknown,
        }),
        checks: Some(checks),
        checks_status: Some(checks_status),
        review_decision: match item.get("reviewDecision").and_then(Value::as_str) {
            Some("APPROVED") => OptionalNullable::Value(PullRequestReviewDecision::Approved),
            Some("CHANGES_REQUESTED") => {
                OptionalNullable::Value(PullRequestReviewDecision::ChangesRequested)
            }
            Some("REVIEW_REQUIRED") => OptionalNullable::Value(PullRequestReviewDecision::Pending),
            _ => OptionalNullable::Null,
        },
        repo_owner: repo.as_ref().map(|(owner, _)| owner.clone()),
        repo_name: repo.map(|(_, name)| name),
        github: OptionalNullable::Missing,
        extra,
    })
}

/// Upstream `parseGitHubPullRequestRepo`: `owner/name` of `/owner/name/pull/N`.
fn parse_pull_request_repo(url: &str) -> Option<(String, String)> {
    let rest = url.split_once("://")?.1;
    let path = rest.split_once('/')?.1;
    let path = path.split(['?', '#']).next().unwrap_or_default();
    let mut segments = path.split('/').filter(|segment| !segment.is_empty());
    let owner = segments.next()?;
    let name = segments.next()?;
    (segments.next()? == "pull").then(|| (owner.to_owned(), name.to_owned()))
}

/// Upstream `pickPullRequestCandidate`.
fn pick_candidate(
    candidates: Vec<Candidate>,
    head_ref: &str,
    head_sha: Option<&str>,
    head_repository_owner: Option<&str>,
) -> Option<Candidate> {
    let mut matching: Vec<Candidate> = candidates
        .into_iter()
        .filter(|candidate| {
            candidate.status.head_ref_name == head_ref
                && candidate.status.repo_owner.is_some()
                && candidate.status.repo_name.is_some()
                && head_repository_owner.is_none_or(|owner| {
                    candidate
                        .head_repository_owner
                        .as_deref()
                        .is_some_and(|login| login.eq_ignore_ascii_case(owner))
                })
        })
        .collect();
    matching.sort_by(|left, right| {
        let rank =
            |candidate: &Candidate| u8::from(candidate.status.state != PullRequestState::Open);
        rank(left)
            .cmp(&rank(right))
            .then_with(|| {
                let exact = |candidate: &Candidate| {
                    head_sha.is_some() && candidate.head_sha.as_deref() == head_sha
                };
                exact(right).cmp(&exact(left))
            })
            .then_with(|| right.updated_at.cmp(&left.updated_at))
            .then_with(|| {
                right
                    .status
                    .number
                    .unwrap_or(0)
                    .cmp(&left.status.number.unwrap_or(0))
            })
    });
    matching.into_iter().next()
}

/// Upstream `computeChecksStatus`.
pub(crate) fn compute_checks_status(checks: &[PullRequestCheck]) -> PullRequestChecksStatus {
    if checks.is_empty() {
        return PullRequestChecksStatus::None;
    }
    if checks
        .iter()
        .any(|check| check.status == PullRequestCheckStatus::Failure)
    {
        return PullRequestChecksStatus::Failure;
    }
    if checks
        .iter()
        .any(|check| check.status == PullRequestCheckStatus::Pending)
    {
        return PullRequestChecksStatus::Pending;
    }
    PullRequestChecksStatus::Success
}

/// Upstream `parseStatusCheckRollup`: checks de-duplicated by name, keeping
/// the most recent.
pub(crate) fn parse_status_check_rollup(
    value: Option<&Value>,
    now_ms: i64,
) -> Vec<PullRequestCheck> {
    let contexts = match value {
        Some(Value::Array(items)) => items.as_slice(),
        Some(Value::Object(object)) => match object.get("contexts") {
            Some(Value::Array(items)) => items.as_slice(),
            _ => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    let mut checks: Vec<(PullRequestCheck, i64)> = Vec::new();
    for context in contexts {
        let Some((check, recency)) = build_check(context, now_ms) else {
            continue;
        };
        match checks
            .iter_mut()
            .find(|(existing, _)| existing.name == check.name)
        {
            Some(existing) if recency > existing.1 => *existing = (check, recency),
            Some(_) => {}
            None => checks.push((check, recency)),
        }
    }
    checks.into_iter().map(|(check, _)| check).collect()
}

fn optional_str<'a>(value: &'a Value, key: &str) -> Option<&'a str> {
    value.get(key).and_then(Value::as_str)
}

fn build_check(context: &Value, now_ms: i64) -> Option<(PullRequestCheck, i64)> {
    match optional_str(context, "__typename")? {
        "CheckRun" => {
            let name = optional_str(context, "name")?.to_owned();
            let workflow_run_id = context
                .get("checkSuite")
                .and_then(|suite| suite.get("workflowRun"))
                .and_then(|run| run.get("databaseId"))
                .and_then(Value::as_u64);
            let started = parse_time(optional_str(context, "startedAt"));
            let completed = parse_time(optional_str(context, "completedAt"));
            let recency = match workflow_run_id {
                Some(id) => i64::try_from(id).unwrap_or(i64::MAX),
                None => {
                    if completed > 0 {
                        completed
                    } else {
                        started
                    }
                }
            };
            let duration = (started > 0)
                .then_some(if completed > 0 { completed } else { now_ms })
                .filter(|ended| *ended >= started)
                .map(|ended| format_duration_seconds((ended - started) / 1_000));
            Some((
                PullRequestCheck {
                    name,
                    status: map_check_run_status(
                        optional_str(context, "status"),
                        optional_str(context, "conclusion"),
                    ),
                    url: RequiredNullable::from(
                        optional_str(context, "detailsUrl").map(str::to_owned),
                    ),
                    workflow: optional_str(context, "workflowName")
                        .or_else(|| {
                            context
                                .pointer("/checkSuite/workflowRun/workflow/name")
                                .and_then(Value::as_str)
                        })
                        .filter(|workflow| !workflow.trim().is_empty())
                        .map(str::to_owned),
                    duration,
                    check_run_id: context.get("databaseId").and_then(Value::as_u64),
                    workflow_run_id,
                    traits: None,
                    extra: JsonObject::new(),
                },
                recency,
            ))
        }
        "StatusContext" => {
            let name = optional_str(context, "context")?.to_owned();
            let status = match optional_str(context, "state") {
                Some("SUCCESS") => PullRequestCheckStatus::Success,
                Some("FAILURE" | "ERROR") => PullRequestCheckStatus::Failure,
                _ => PullRequestCheckStatus::Pending,
            };
            Some((
                PullRequestCheck {
                    name,
                    status,
                    url: RequiredNullable::from(
                        optional_str(context, "targetUrl").map(str::to_owned),
                    ),
                    workflow: None,
                    duration: None,
                    check_run_id: None,
                    workflow_run_id: None,
                    traits: None,
                    extra: JsonObject::new(),
                },
                parse_time(optional_str(context, "createdAt")),
            ))
        }
        _ => None,
    }
}

/// Upstream `mapCheckRunStatus`.
fn map_check_run_status(status: Option<&str>, conclusion: Option<&str>) -> PullRequestCheckStatus {
    if status != Some("COMPLETED") {
        return PullRequestCheckStatus::Pending;
    }
    match conclusion {
        Some("SUCCESS") => PullRequestCheckStatus::Success,
        Some("FAILURE" | "TIMED_OUT" | "ACTION_REQUIRED") => PullRequestCheckStatus::Failure,
        Some("CANCELLED") => PullRequestCheckStatus::Cancelled,
        Some("SKIPPED" | "NEUTRAL") => PullRequestCheckStatus::Skipped,
        _ => PullRequestCheckStatus::Pending,
    }
}

/// Milliseconds since the epoch, 0 when absent or unparseable (upstream
/// `parseOptionalTime`). gh reports an unset time as `0001-01-01T00:00:00Z`.
pub(super) fn parse_time(value: Option<&str>) -> i64 {
    value
        .and_then(crate::services::workspace::iso8601_to_unix_ms)
        .filter(|ms| *ms > 0)
        .unwrap_or(0)
}

/// Upstream `formatDurationSeconds`.
pub(crate) fn format_duration_seconds(total_seconds: i64) -> String {
    let hours = total_seconds / 3_600;
    let minutes = total_seconds % 3_600 / 60;
    let seconds = total_seconds % 60;
    let mut parts = Vec::new();
    if hours > 0 {
        parts.push(format!("{hours}h"));
    }
    if minutes > 0 {
        parts.push(format!("{minutes}m"));
    }
    if seconds > 0 || parts.is_empty() {
        parts.push(format!("{seconds}s"));
    }
    parts.join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn gh_failure_reports_subcommand_without_echoed_input() {
        let error = command_result(
            &["pr", "create", "--title", "private title"],
            CommandOutput {
                success: false,
                code: Some(1),
                stdout: String::new(),
                stderr: "invalid title: private title".into(),
            },
        )
        .unwrap_err();
        assert_eq!(error.message(), "gh pr create failed (exit code: 1)");
    }

    #[test]
    fn forge_targets_follow_upstream_hosts() {
        assert_eq!(
            forge_target(Some("git@github.com:org/repo.git")),
            ForgeTarget::GitHub {
                web_host: "github.com".to_owned()
            }
        );
        assert_eq!(
            forge_target(Some("ssh://git@ssh.github.com:443/org/repo.git")),
            ForgeTarget::GitHub {
                web_host: "github.com".to_owned()
            }
        );
        assert_eq!(
            forge_target(Some("https://gitlab.example/org/repo.git")),
            ForgeTarget::Unresolved {
                host: "gitlab.example".to_owned()
            }
        );
        assert_eq!(forge_target(None), ForgeTarget::None);
    }

    #[test]
    fn pull_request_status_maps_gh_json() {
        let item = json!({
            "number": 366,
            "url": "https://github.com/org/repo/pull/366",
            "title": "Implement it",
            "state": "MERGED",
            "isDraft": false,
            "baseRefName": "main",
            "headRefName": "feature/x",
            "headRefOid": "abc123",
            "mergedAt": "2026-12-01T00:00:00Z",
            "reviewDecision": "APPROVED",
            "mergeable": "UNKNOWN",
            "statusCheckRollup": [
                {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "SUCCESS",
                 "detailsUrl": "https://example/1", "workflowName": "CI",
                 "startedAt": "2026-12-01T00:00:00Z", "completedAt": "2026-12-01T00:03:12Z"},
                {"__typename": "CheckRun", "name": "build", "status": "COMPLETED", "conclusion": "FAILURE",
                 "detailsUrl": "https://example/0", "startedAt": "2026-11-30T00:00:00Z",
                 "completedAt": "2026-11-30T00:01:00Z"},
                {"__typename": "StatusContext", "context": "ci/legacy", "state": "PENDING", "targetUrl": null}
            ]
        });
        let status = to_pull_request_status(&item, "fallback", 0).expect("status");
        assert_eq!(status.number, Some(366));
        assert_eq!(status.state, PullRequestState::Merged);
        assert!(status.is_merged);
        assert_eq!(status.repo_owner.as_deref(), Some("org"));
        assert_eq!(status.repo_name.as_deref(), Some("repo"));
        assert_eq!(
            status.review_decision,
            OptionalNullable::Value(PullRequestReviewDecision::Approved)
        );
        let checks = status.checks.expect("checks");
        assert_eq!(checks.len(), 2);
        assert_eq!(checks[0].status, PullRequestCheckStatus::Success);
        assert_eq!(checks[0].duration.as_deref(), Some("3m 12s"));
        assert_eq!(checks[0].workflow.as_deref(), Some("CI"));
        assert_eq!(checks[1].status, PullRequestCheckStatus::Pending);
        assert_eq!(status.checks_status, Some(PullRequestChecksStatus::Pending));
        assert_eq!(status.extra.get("headSha"), Some(&json!("abc123")));
    }

    #[test]
    fn checks_status_aggregates_like_upstream() {
        let check = |status| PullRequestCheck {
            name: "x".to_owned(),
            status,
            url: RequiredNullable::null(),
            workflow: None,
            duration: None,
            check_run_id: None,
            workflow_run_id: None,
            traits: None,
            extra: JsonObject::new(),
        };
        assert_eq!(compute_checks_status(&[]), PullRequestChecksStatus::None);
        assert_eq!(
            compute_checks_status(&[
                check(PullRequestCheckStatus::Skipped),
                check(PullRequestCheckStatus::Cancelled)
            ]),
            PullRequestChecksStatus::Success
        );
        assert_eq!(
            compute_checks_status(&[
                check(PullRequestCheckStatus::Pending),
                check(PullRequestCheckStatus::Failure)
            ]),
            PullRequestChecksStatus::Failure
        );
    }

    #[test]
    fn fork_pull_request_query_encodes_like_url_search_params() {
        assert_eq!(
            form_urlencode(&[
                ("state", "all"),
                ("per_page", FORK_PR_PAGE_SIZE),
                ("head", "octo:feature/x y"),
            ]),
            "state=all&per_page=100&head=octo%3Afeature%2Fx+y"
        );
    }

    #[test]
    fn durations_format_like_upstream() {
        assert_eq!(format_duration_seconds(0), "0s");
        assert_eq!(format_duration_seconds(3_723), "1h 2m 3s");
        assert_eq!(format_duration_seconds(120), "2m");
    }

    #[test]
    fn github_merge_facts_match_workspace_and_checkout_wire_shapes() {
        use serde_json::json;
        let node = json!({
            "number":7,"url":"https://github.com/org/repo/pull/7","title":"PR",
            "state":"OPEN","headRefName":"topic","headRepositoryOwner":{"login":"org"},
            "mergeStateStatus":"BLOCKED","viewerCanDisableAutoMerge":true,
            "viewerCanMergeAsAdmin":true,"isMergeQueueEnabled":true,"isInMergeQueue":true,
            "autoMergeRequest":{"mergeMethod":"SQUASH","enabledBy":{"login":"alice"}}
        });
        let repo = json!({"autoMergeAllowed":true,"squashMergeAllowed":true,
            "viewerDefaultMergeMethod":"SQUASH","pullRequests":{"nodes":[node]}});
        let batch = select_batch_pr(
            &repo,
            repo["pullRequests"]["nodes"].as_array().expect("nodes"),
            "topic",
            None,
            "org",
            0,
        )
        .expect("batch PR");
        let mut single = to_pull_request_status(&node, "topic", 0).expect("single PR");
        apply_merge_response(
            &mut single,
            &json!({"data":{"repository":{"pullRequest":null}}}),
        );
        assert!(!single.extra.contains_key("forgeSpecific"));
        let mut single_repo = repo.clone();
        single_repo["pullRequest"] = node;
        apply_merge_response(&mut single, &json!({"data":{"repository":single_repo}}));
        let expected = json!({
            "mergeStateStatus":"BLOCKED",
            "autoMergeRequest":{"enabledAt":null,"mergeMethod":"SQUASH","enabledBy":"alice"},
            "viewerCanEnableAutoMerge":false,"viewerCanDisableAutoMerge":true,
            "viewerCanMergeAsAdmin":true,"viewerCanUpdateBranch":false,
            "isMergeQueueEnabled":true,"isInMergeQueue":true,
            "repository":{"autoMergeAllowed":true,"mergeCommitAllowed":false,
                "squashMergeAllowed":true,"rebaseMergeAllowed":false,"viewerDefaultMergeMethod":"SQUASH"}
        });
        let mut tagged = expected.clone();
        tagged["forge"] = json!("github");
        for pr in [batch, single] {
            assert_eq!(json!(pr)["forgeSpecific"], tagged);
            let checkout = json!(super::super::normalize_pr_status(&pr, None));
            assert_eq!(checkout["forgeSpecific"], tagged);
            assert_eq!(checkout["github"], expected);
        }
    }
}
