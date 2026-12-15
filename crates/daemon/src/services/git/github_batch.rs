//! Host-local GitHub PR polling, matching github-service.ts v0.20.3.
//! Each checkout keeps its poll claim and waits for its own reply. The host
//! serializes GraphQL waves so quota from one applies to the next.
use std::collections::{HashMap, VecDeque};
use std::fmt::Write;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use paseo_protocol::{
    PullRequestCheck, PullRequestCheckStatus, PullRequestState, WorkspacePullRequest,
};
use serde_json::{Value, json};
use tokio::sync::{Mutex as AsyncMutex, oneshot};

use super::forge::{self, ForgeAuthState, ForgeSnapshot, GhCli};
use super::{GitFacts, GitInner, unix_time_ms};
use crate::services::workspace::{iso8601_to_unix_ms, remote::parse_git_remote_location};

const BATCH_MAX: usize = 25;
const CANDIDATE_LIMIT: usize = 10;
const CACHE_MAX: usize = 512;
// Workspace reads finish independently, including on the first listing.
const COLLECT: Duration = Duration::from_millis(200);

pub(super) fn next_due(previous: Option<Instant>, interval: Duration) -> Instant {
    static GRID: OnceLock<Instant> = OnceLock::new();
    let grid = *GRID.get_or_init(Instant::now);
    let now = Instant::now();
    let align = |at: Instant| {
        let ticks = at.duration_since(grid).as_nanos().div_ceil(5_000_000_000);
        grid + Duration::from_secs(ticks as u64 * 5)
    };
    let due = align(previous.unwrap_or(now) + interval);
    if due < now {
        align(now + interval)
    } else {
        due
    }
}

pub(super) enum Outcome {
    Loaded(Box<ForgeSnapshot>, Option<String>),
    Legacy,
    Paused(Instant),
}

impl Outcome {
    fn loaded(
        auth: ForgeAuthState,
        pr: Option<WorkspacePullRequest>,
        parent: Option<String>,
    ) -> Self {
        let mut snapshot = ForgeSnapshot::new(auth, Some("github".into()));
        snapshot.pull_request = pr;
        Self::Loaded(Box::new(snapshot), parent)
    }
}

#[derive(Default)]
pub(super) struct Poller {
    hosts: Mutex<HashMap<String, Arc<Host>>>,
}

#[derive(Default)]
struct Host {
    pending: Mutex<Vec<Job>>,
    state: Arc<AsyncMutex<HostState>>,
}

#[derive(Default)]
struct HostState {
    paused_until: Option<Instant>,
    redirects: HashMap<Repo, Redirect>,
    frozen: VecDeque<(CheckKey, Vec<PullRequestCheck>)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Repo {
    owner: String,
    name: String,
}

#[derive(Clone)]
struct Redirect {
    parent: Repo,
    fork_owner: String,
}

struct Job {
    cwd: PathBuf,
    entry: Option<Entry>,
    reply: oneshot::Sender<Outcome>,
}

struct Entry {
    origin: Repo,
    branch: String,
    head_ref: String,
    head_sha: Option<String>,
    owner: Option<String>,
}

impl Entry {
    fn new(facts: &GitFacts) -> Option<Self> {
        let branch = facts.current_branch.clone()?;
        let remote = parse_git_remote_location(facts.remote_url.as_deref()?)?;
        let (owner, name) = remote.path.split_once('/')?;
        let target = facts.pull_request_target.as_ref();
        // A numbered worktree binding must be resolved by number, even if
        // the branch now has a newer open pull request.
        if owner.is_empty()
            || name.is_empty()
            || name.contains('/')
            || target.is_some_and(|t| t.number.is_some())
        {
            return None;
        }
        Some(Self {
            origin: Repo {
                owner: owner.into(),
                name: name.into(),
            },
            head_ref: target.map_or_else(|| branch.clone(), |t| t.head_ref.clone()),
            head_sha: facts.head_sha.clone(),
            owner: target.and_then(|t| t.owner.clone()),
            branch,
        })
    }
}

pub(super) async fn poll(
    inner: &Arc<GitInner>,
    host: &str,
    cwd: &str,
    facts: &GitFacts,
) -> Option<Outcome> {
    let queue = inner
        .github
        .hosts
        .lock()
        .expect("GitHub hosts")
        .entry(host.to_owned())
        .or_default()
        .clone();
    if let Ok(state) = queue.state.try_lock()
        && let Some(until) = state.paused_until.filter(|until| *until > Instant::now())
    {
        return Some(Outcome::Paused(until));
    }
    let (reply, result) = oneshot::channel();
    let first = {
        let mut pending = queue.pending.lock().expect("GitHub queue");
        pending.push(Job {
            cwd: cwd.into(),
            entry: Entry::new(facts),
            reply,
        });
        pending.len() == 1
    };
    if first {
        let inner = inner.clone();
        let host = host.to_owned();
        tokio::spawn(async move {
            tokio::time::sleep(COLLECT).await;
            let mut state = queue.state.clone().lock_owned().await;
            let jobs = std::mem::take(&mut *queue.pending.lock().expect("GitHub queue"));
            let Ok(_permit) = inner.forge_permits.acquire().await else {
                return;
            };
            let service = inner.clone();
            let _ = tokio::task::spawn_blocking(move || {
                let mut jobs = jobs.into_iter();
                while jobs.len() > 0 {
                    let batch = jobs.by_ref().take(BATCH_MAX).collect::<Vec<_>>();
                    state.run(&service, &host, batch);
                }
            })
            .await;
        });
    }
    result.await.ok()
}

const PR_FIELDS: &str = r#"
fragment PaseoPollPullRequest on PullRequest {
  number url title state isDraft baseRefName headRefName headRefOid updatedAt mergedAt
  mergeable reviewDecision headRepositoryOwner { login }
  mergeStateStatus autoMergeRequest { enabledAt mergeMethod enabledBy { login } }
  viewerCanEnableAutoMerge viewerCanDisableAutoMerge viewerCanMergeAsAdmin
  viewerCanUpdateBranch isMergeQueueEnabled isInMergeQueue
}"#;

const CHECK_FIELDS: &str = r#"
  __typename
  ... on CheckRun {
    id databaseId name status conclusion detailsUrl startedAt completedAt
    checkSuite { workflowRun { databaseId workflow { name } } }
  }
  ... on StatusContext { id context state targetUrl createdAt }
"#;

struct Target<'a> {
    index: usize,
    entry: &'a Entry,
    redirect: Option<Redirect>,
}

impl Target<'_> {
    fn repo(&self) -> &Repo {
        self.redirect
            .as_ref()
            .map_or(&self.entry.origin, |r| &r.parent)
    }

    fn parent(&self) -> Option<String> {
        self.redirect
            .as_ref()
            .map(|r| format!("{}/{}", r.parent.owner, r.parent.name))
    }

    fn fork_redirect(&self, repo: &Value) -> Option<Redirect> {
        if self.redirect.is_some() || repo["isFork"] != true {
            return None;
        }
        Some(Redirect {
            parent: Repo {
                owner: repo.pointer("/parent/owner/login")?.as_str()?.into(),
                name: repo.pointer("/parent/name")?.as_str()?.into(),
            },
            fork_owner: self.canonical_owner(repo).into(),
        })
    }

    fn canonical_owner<'a>(&'a self, repo: &'a Value) -> &'a str {
        repo.pointer("/owner/login")
            .and_then(Value::as_str)
            .unwrap_or(&self.repo().owner)
    }

    /// A selected PR needs checks. Otherwise the result is already decided.
    fn select(&self, repo: &Value, origin: &Value) -> Result<Checks, Outcome> {
        let nodes = repo
            .pointer("/pullRequests/nodes")
            .and_then(Value::as_array)
            .ok_or(Outcome::Legacy)?;
        if nodes.iter().any(|node| !node["number"].is_u64()) {
            return Err(Outcome::Legacy);
        }
        let owner = self
            .entry
            .owner
            .as_deref()
            .or_else(|| self.redirect.as_ref().map(|r| r.fork_owner.as_str()))
            .unwrap_or_else(|| self.canonical_owner(repo));
        let empty = || Outcome::loaded(ForgeAuthState::Authenticated, None, self.parent());
        let Some(pr) = forge::select_batch_pr(
            nodes,
            &self.entry.head_ref,
            self.entry.head_sha.as_deref(),
            owner,
            unix_time_ms(),
        ) else {
            // Same-named fork PRs can crowd the checkout's PR off a full page.
            return Err(
                if repo["isFork"] == true
                    || self.redirect.is_some()
                    || nodes.len() >= CANDIDATE_LIMIT
                {
                    Outcome::Legacy
                } else {
                    empty()
                },
            );
        };
        let number = pr.number.ok_or(Outcome::Legacy)?;
        let mut key = None;
        if pr.state != PullRequestState::Open {
            let origin = if self.redirect.is_some() {
                origin
            } else {
                repo
            };
            if origin.is_null() {
                return Err(Outcome::Legacy);
            }
            if origin
                .pointer("/defaultBranchRef/name")
                .and_then(Value::as_str)
                == Some(self.entry.branch.as_str())
            {
                return Err(empty());
            }
            if let Some(sha) = pr.extra.get("headSha").and_then(Value::as_str) {
                key = Some(CheckKey {
                    repo: self.repo().clone(),
                    number,
                    sha: sha.into(),
                });
            }
        }
        Ok(Checks {
            index: self.index,
            repo: self.repo().clone(),
            number,
            pr,
            parent: self.parent(),
            key,
        })
    }
}

fn status_query(targets: &[Target<'_>]) -> String {
    let mut doc = String::from(
        "query PaseoBatchPullRequestStatus {\n  rateLimit { limit remaining resetAt }\n",
    );
    for (i, target) in targets.iter().enumerate() {
        let repo = target.repo();
        writeln!(doc, r#"  t{i}: repository(owner: {}, name: {}) {{
    owner {{ login }} defaultBranchRef {{ name }} isFork parent {{ owner {{ login }} name }}
    autoMergeAllowed mergeCommitAllowed squashMergeAllowed rebaseMergeAllowed viewerDefaultMergeMethod
    pullRequests(headRefName: {}, first: {CANDIDATE_LIMIT}, orderBy: {{field: CREATED_AT, direction: DESC}}) {{
      nodes {{ ...PaseoPollPullRequest }}
    }}
  }}"#, json!(repo.owner), json!(repo.name), json!(target.entry.head_ref)).unwrap();
        if target.redirect.is_some() {
            let origin = &target.entry.origin;
            writeln!(
                doc,
                "  origin{i}: repository(owner: {}, name: {}) {{ defaultBranchRef {{ name }} }}",
                json!(origin.owner),
                json!(origin.name)
            )
            .unwrap();
        }
    }
    doc.push('}');
    doc.push_str(PR_FIELDS);
    doc
}

#[derive(PartialEq, Eq)]
struct CheckKey {
    repo: Repo,
    number: u64,
    sha: String,
}

struct Checks {
    index: usize,
    repo: Repo,
    number: u64,
    pr: WorkspacePullRequest,
    parent: Option<String>,
    key: Option<CheckKey>,
}

fn checks_query(pending: &[Checks]) -> String {
    let mut doc = String::from(
        "query PaseoBatchPullRequestChecks {\n  rateLimit { limit remaining resetAt }\n",
    );
    for (i, item) in pending.iter().enumerate() {
        writeln!(
            doc,
            r#"  t{i}: repository(owner: {}, name: {}) {{
    pullRequest(number: {}) {{
      commits(last: 1) {{ nodes {{ commit {{
        statusCheckRollup {{ state contexts(first: 100) {{ nodes {{ {CHECK_FIELDS} }} }} }}
      }} }} }}
    }}
  }}"#,
            json!(item.repo.owner),
            json!(item.repo.name),
            item.number
        )
        .unwrap();
    }
    doc.push('}');
    doc
}

fn pause_until(rate: &Value, now_ms: i64) -> Option<Instant> {
    let limit = rate["limit"].as_u64()?;
    let remaining = rate["remaining"].as_u64()?;
    if remaining as u128 * 5 > limit as u128 * 2 {
        return None;
    }
    let reset = iso8601_to_unix_ms(rate["resetAt"].as_str()?)?;
    let wait = reset + 1_000 - now_ms;
    (wait > 0).then(|| Instant::now() + Duration::from_millis(wait as u64))
}

/// An error may null only a nested field. Treat the entire affected alias
/// as unavailable without losing healthy siblings, including on exit code 1.
fn aliases(mut response: Value) -> Value {
    let mut data = response
        .get_mut("data")
        .map(Value::take)
        .unwrap_or_default();
    if let Some(errors) = response["errors"].as_array() {
        for error in errors {
            if let Some(alias) = error.pointer("/path/0").and_then(Value::as_str)
                && let Some(object) = data.as_object_mut()
            {
                object.remove(alias);
            }
        }
    }
    data
}

impl HostState {
    fn run(&mut self, inner: &GitInner, host: &str, jobs: Vec<Job>) {
        let gh = GhCli {
            program: &inner.gh_program,
            host,
            cwd: &jobs[0].cwd,
        };
        // Missing or malformed results stay on the legacy path. Only a
        // complete answer may replace the checkout's last good snapshot.
        let mut results: Vec<_> = jobs.iter().map(|_| Outcome::Legacy).collect();
        let paused = self.load(inner, &gh, &jobs, &mut results).err();
        for (job, result) in jobs.into_iter().zip(results) {
            let _ = job.reply.send(paused.map_or(result, Outcome::Paused));
        }
    }

    fn query(&mut self, gh: &GhCli<'_>, document: &str) -> Result<Value, Instant> {
        let body = gh.graphql(document).unwrap_or(Value::Null);
        if let Some(until) = pause_until(&body["data"]["rateLimit"], unix_time_ms()) {
            self.paused_until = Some(until);
            return Err(until);
        }
        Ok(aliases(body))
    }

    fn load(
        &mut self,
        inner: &GitInner,
        gh: &GhCli<'_>,
        jobs: &[Job],
        results: &mut [Outcome],
    ) -> Result<(), Instant> {
        if let Some(until) = self.paused_until.filter(|until| *until > Instant::now()) {
            return Err(until);
        }
        let mut targets: Vec<_> = jobs
            .iter()
            .enumerate()
            .filter_map(|(index, job)| {
                let entry = job.entry.as_ref()?;
                Some(Target {
                    index,
                    entry,
                    redirect: self.redirects.get(&entry.origin).cloned(),
                })
            })
            .collect();
        if targets.is_empty() {
            return Ok(());
        }
        let auth = inner.resolver.github_auth(gh);
        if auth != ForgeAuthState::Authenticated {
            results.fill_with(|| Outcome::loaded(auth, None, None));
            return Ok(());
        }
        let mut pending = Vec::new();
        while !targets.is_empty() {
            let data = self.query(gh, &status_query(&targets))?;
            let mut redirected = Vec::new();
            for (i, mut target) in targets.into_iter().enumerate() {
                let repo = &data[format!("t{i}")];
                if let Some(redirect) = target.fork_redirect(repo) {
                    self.redirects
                        .insert(target.entry.origin.clone(), redirect.clone());
                    target.redirect = Some(redirect);
                    redirected.push(target);
                    continue;
                }
                let item = match target.select(repo, &data[format!("origin{i}")]) {
                    Ok(item) => item,
                    Err(result) => {
                        results[target.index] = result;
                        continue;
                    }
                };
                if let Some(key) = &item.key
                    && let Some(pos) = self.frozen.iter().position(|(k, _)| k == key)
                {
                    let (_, checks) = self.frozen.remove(pos).expect("cached checks");
                    self.finish(item, checks, results);
                } else {
                    pending.push(item);
                }
            }
            targets = redirected;
        }
        if !pending.is_empty() {
            let data = self.query(gh, &checks_query(&pending))?;
            for (i, item) in pending.into_iter().enumerate() {
                if let Some(checks) = parse_checks(&data[format!("t{i}")]) {
                    self.finish(item, checks, results);
                }
            }
        }
        Ok(())
    }

    fn finish(&mut self, mut item: Checks, checks: Vec<PullRequestCheck>, results: &mut [Outcome]) {
        // A failed rollup can still have pending checks.
        if let Some(key) = item.key
            && !checks
                .iter()
                .any(|check| check.status == PullRequestCheckStatus::Pending)
        {
            self.frozen.retain(|(k, _)| k != &key);
            self.frozen.push_back((key, checks.clone()));
            if self.frozen.len() > CACHE_MAX {
                self.frozen.pop_front();
            }
        }
        item.pr.checks_status = Some(forge::compute_checks_status(&checks));
        item.pr.checks = Some(checks);
        results[item.index] =
            Outcome::loaded(ForgeAuthState::Authenticated, Some(item.pr), item.parent);
    }
}

fn parse_checks(repo: &Value) -> Option<Vec<PullRequestCheck>> {
    let commits = repo.pointer("/pullRequest/commits/nodes")?.as_array()?;
    let Some(first) = commits.first() else {
        return Some(Vec::new());
    };
    let rollup = first.get("commit")?.get("statusCheckRollup")?;
    if rollup.is_null() {
        return Some(Vec::new());
    }
    let contexts = rollup.pointer("/contexts/nodes")?;
    contexts.as_array()?;
    Some(forge::parse_status_check_rollup(
        Some(contexts),
        unix_time_ms(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reserve_includes_reset_grace_but_ignores_stale_or_invalid_limits() {
        let mut rate = json!({"limit":100,"remaining":40,"resetAt":"1970-01-01T00:00:01Z"});
        assert!(pause_until(&rate, 1999).is_some());
        assert!(pause_until(&rate, 2000).is_none());
        rate["remaining"] = json!(41);
        assert!(pause_until(&rate, 0).is_none());
        rate["remaining"] = json!(0);
        rate["resetAt"] = json!("invalid");
        assert!(pause_until(&rate, 0).is_none());
    }

    #[test]
    fn canonical_owner_and_explicit_owner_filter_before_sha_preference() {
        let node = |number, owner: &str, sha: &str| {
            json!({
                "number":number, "url":format!("https://github.com/org/widgets/pull/{number}"),
                "title":"PR", "state":"OPEN", "headRefName":"feature", "headRefOid":sha,
                "headRepositoryOwner":{"login":owner}
            })
        };
        let repo = json!({"owner":{"login":"Org"},"pullRequests":{"nodes":[
            node(5, "fork", "exact"), node(4, "org", "other"), node(3, "ORG", "exact")
        ]}});
        let mut entry = Entry {
            origin: Repo {
                owner: "old-org".into(),
                name: "widgets".into(),
            },
            branch: "feature".into(),
            head_ref: "feature".into(),
            head_sha: Some("exact".into()),
            owner: None,
        };
        let pick = |entry: &Entry| {
            Target {
                index: 0,
                entry,
                redirect: None,
            }
            .select(&repo, &Value::Null)
            .ok()
            .map(|item| item.number)
        };
        assert_eq!(pick(&entry), Some(3));
        entry.owner = Some("Fork".into());
        assert_eq!(pick(&entry), Some(5));
    }
}
