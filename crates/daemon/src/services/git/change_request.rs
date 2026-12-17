//! Forge routing and GitHub change-request watches.

mod gitea;
mod gitlab;

use std::collections::{HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use paseo_core::http_url::parse_http_url;
use regex::Regex;
use serde_json::Value;

use super::forge::{ForgeAuthState, GhCli};
use crate::router::unix_time_ms;
use crate::services::change_requests::{
    Activity, ActivityKind, BoxFuture, ChangeRequestFetcher, ChangeRequestSnapshotData,
    ChangeRequestStatus, Check, CheckState, RequestState, ResolvedChangeRequest,
};
use crate::services::process::run_bounded;
use crate::services::workspace::iso8601_to_unix_ms;

const INVALID_URL: &str = "Enter a supported change request URL.";
const INVALID_PR: &str = "Enter a GitHub pull request URL.";
const CLI_MISSING: &str = "GitHub CLI (gh) is not installed or not in PATH";
const AUTH_FAILED: &str = "GitHub CLI authentication failed";

struct PullRequest {
    host: String,
    owner: String,
    repo: String,
    number: i32,
}

impl PullRequest {
    fn parse(input: &str) -> Option<Self> {
        static PR: LazyLock<Regex> = LazyLock::new(|| {
            Regex::new(
                r"(?i-u)^https://([a-z0-9.-]+)/([a-z0-9_-]+)/([a-z0-9_.-]+)/pull/([0-9]+)/?$",
            )
            .expect("GitHub PR pattern")
        });
        let input = input.trim();
        if input.contains(char::is_whitespace) {
            return None;
        }
        let parts = PR.captures(input.split(['?', '#']).next()?)?;
        let host = parts[1].trim_end_matches('.').to_ascii_lowercase();
        let number = parts[4].parse().ok()?;
        if host.is_empty() || number < 1 || matches!(&parts[3], "." | "..") {
            return None;
        }
        Some(Self {
            host,
            owner: parts[2].to_ascii_lowercase(),
            repo: parts[3].to_ascii_lowercase(),
            number,
        })
    }

    fn selection(&self, fields: &str) -> String {
        format!(
            "repository(owner: \"{}\", name: \"{}\") {{ pullRequest(number: {}) {{ {fields} }} }}",
            self.owner, self.repo, self.number
        )
    }
}

pub(crate) fn canonical_url(input: &str) -> Result<String, String> {
    github_url(input)
        .or_else(|_| gitlab::canonical(input.trim()))
        .or_else(|_| gitea::canonical(input.trim()))
}

fn github_url(input: &str) -> Result<String, String> {
    let pr = PullRequest::parse(input).ok_or(INVALID_PR)?;
    Ok(format!(
        "https://{}/{}/{}/pull/{}",
        pr.host, pr.owner, pr.repo, pr.number
    ))
}

type Probe = Mutex<Option<(Instant, Result<(), &'static str>)>>;

#[derive(Default)]
struct HostPauses(Mutex<HashMap<String, Instant>>);

impl HostPauses {
    fn until(&self, host: &str) -> Option<Instant> {
        self.0
            .lock()
            .expect("GitHub watch pauses")
            .get(host)
            .copied()
            .filter(|until| *until > Instant::now())
    }

    fn pause(&self, host: &str, reset_ms: Option<i64>) {
        let wait = reset_ms
            .map(|ms| ms.saturating_sub(unix_time_ms()))
            .filter(|ms| *ms > 0)
            .unwrap_or(60_000);
        let until = Instant::now() + Duration::from_millis(wait as u64);
        self.0
            .lock()
            .expect("GitHub watch pauses")
            .entry(host.to_owned())
            .and_modify(|old| *old = (*old).max(until))
            .or_insert(until);
    }

    fn graphql(&self, gh: &GhCli<'_>, query: &str) -> Option<Value> {
        // Check every page, including requests queued before another watch paused.
        if self.until(gh.host).is_some() {
            return None;
        }
        let field = format!("query={query}");
        let mut args = vec!["api", "graphql", "-f", &field];
        if gh.host != "github.com" {
            args.extend(["--hostname", gh.host]);
        }
        // GhCli::graphql drops stderr, which can be the only throttle signal.
        let output = run_bounded(
            gh.program,
            &args,
            gh.cwd,
            &[
                ("GH_HOST", gh.host),
                ("GH_PROMPT_DISABLED", "1"),
                ("GH_NO_UPDATE_NOTIFIER", "1"),
                ("NO_COLOR", "1"),
            ],
            None,
            Duration::from_secs(30),
        )
        .ok()?;
        let body: Value = serde_json::from_str(&output.stdout).unwrap_or(Value::Null);
        let rate = &body["data"]["rateLimit"];
        let limited = |message: &str| {
            let message = message.to_ascii_lowercase();
            message.contains("rate limit")
                || message.contains("rate_limit")
                || message.contains("http 429")
        };
        if rate["remaining"] == 0
            || limited(&output.stderr)
            || body["errors"].as_array().is_some_and(|errors| {
                errors.iter().any(|e| {
                    e["type"] == "RATE_LIMITED" || e["message"].as_str().is_some_and(limited)
                })
            })
        {
            let reset = rate["resetAt"]
                .as_str()
                .and_then(iso8601_to_unix_ms)
                .or_else(|| {
                    let stdout = gh.run(&["api", "rate_limit"]).ok()?;
                    let limits: Value = serde_json::from_str(&stdout).ok()?;
                    limits["resources"]["graphql"]["reset"]
                        .as_i64()?
                        .checked_mul(1000)
                });
            self.pause(gh.host, reset);
        }
        (!body.is_null()).then_some(body)
    }
}

struct GithubChangeRequests {
    pauses: Arc<HostPauses>,
    program: PathBuf,
    probes: Mutex<HashMap<String, Arc<Probe>>>,
}

impl GithubChangeRequests {
    pub(crate) fn new(gh_program: PathBuf) -> Self {
        Self {
            program: gh_program,
            pauses: Arc::default(),
            probes: Mutex::default(),
        }
    }

    async fn authenticate(&self, host: &str) -> Result<(), &'static str> {
        let probe = self
            .probes
            .lock()
            .expect("GitHub watch hosts")
            .entry(host.to_owned())
            .or_default()
            .clone();
        let host = host.to_owned();
        let program = self.program.clone();
        tokio::task::spawn_blocking(move || {
            let mut cached = probe.lock().expect("GitHub watch probe");
            if let Some((when, result)) = *cached
                && (result.is_ok() || when.elapsed() < super::resolver::RETRY)
            {
                return result;
            }
            // Upstream probes the CLI login without inheriting token overrides.
            let result = match run_bounded(
                &program,
                &["api", "--hostname", &host, "--silent", "user"],
                Path::new("."),
                &[
                    ("GH_PROMPT_DISABLED", "1"),
                    ("GH_NO_UPDATE_NOTIFIER", "1"),
                    ("GH_HOST", &host),
                    ("GH_TOKEN", ""),
                    ("GITHUB_TOKEN", ""),
                    ("GH_ENTERPRISE_TOKEN", ""),
                    ("GITHUB_ENTERPRISE_TOKEN", ""),
                ],
                None,
                Duration::from_secs(30),
            ) {
                Ok(output) if output.success => Ok(()),
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied
                    ) =>
                {
                    Err(CLI_MISSING)
                }
                _ => Err(AUTH_FAILED),
            };
            *cached = Some((Instant::now(), result));
            result
        })
        .await
        .unwrap_or(Err(AUTH_FAILED))
    }
}

pub(crate) struct ForgeChangeRequests {
    github: GithubChangeRequests,
    glab: PathBuf,
    tea: PathBuf,
    gitlab_polls: Mutex<HashSet<String>>,
    review_caches: Mutex<HashMap<String, gitea::ReviewCache>>,
}

impl ForgeChangeRequests {
    pub(crate) fn new(gh: PathBuf, glab: PathBuf, tea: PathBuf) -> Self {
        Self {
            github: GithubChangeRequests::new(gh),
            glab,
            tea,
            gitlab_polls: Mutex::default(),
            review_caches: Mutex::default(),
        }
    }
}

impl ChangeRequestFetcher for ForgeChangeRequests {
    fn paused_until(&self, cr: &ResolvedChangeRequest) -> Option<tokio::time::Instant> {
        // The worker checks pauses immediately before fetch_known only on
        // established watches. Registration skips this check, including when
        // both reads would otherwise carry an empty set of activity IDs.
        if cr.forge == "gitlab" {
            self.gitlab_polls
                .lock()
                .expect("GitLab polls")
                .insert(cr.url.clone());
        }
        if cr.forge != "github" {
            return None;
        }
        self.github
            .pauses
            .until(&PullRequest::parse(&cr.url)?.host)
            .map(Into::into)
    }

    fn resolve(&self, url: &str) -> BoxFuture<'_, Result<ResolvedChangeRequest, String>> {
        let input = url.trim().to_owned();
        Box::pin(async move {
            let parsed = parse_http_url(&input).map_err(|_| INVALID_URL)?;
            if input.contains(char::is_whitespace)
                || !parsed.username().is_empty()
                || parsed.password().is_some()
            {
                return Err(INVALID_URL.into());
            }
            let host = parsed.host_str().ok_or(INVALID_URL)?.trim_end_matches('.');
            if host.is_empty() {
                return Err(INVALID_URL.into());
            }
            let authority = parsed
                .port()
                .map_or_else(|| host.to_owned(), |port| format!("{host}:{port}"));
            let forge = match host {
                "github.com" => "github".to_owned(),
                "gitlab.com" => "gitlab".to_owned(),
                "gitea.com" => "gitea".to_owned(),
                "codeberg.org" => "codeberg".to_owned(),
                _ if self.github.authenticate(&authority).await.is_ok() => "github".to_owned(),
                _ if gitlab::authenticated(&self.glab, &authority).await => "gitlab".to_owned(),
                _ => gitea::resolve_forge(&self.tea, &input).await.ok_or_else(|| format!(
                    "Could not recognize a supported forge for host {host}. Authenticate the forge CLI for this host first."
                ))?,
            };
            let url = match forge.as_str() {
                "github" => github_url(&input)?,
                "gitlab" => gitlab::canonical(&input)?,
                _ => gitea::canonical(&input)?,
            };
            Ok(ResolvedChangeRequest { forge, url })
        })
    }

    fn fetch(
        &self,
        cr: &ResolvedChangeRequest,
    ) -> BoxFuture<'_, Result<ChangeRequestSnapshotData, String>> {
        self.fetch_known(cr, Arc::default())
    }

    fn fetch_known(
        &self,
        cr: &ResolvedChangeRequest,
        seen: Arc<HashSet<String>>,
    ) -> BoxFuture<'_, Result<ChangeRequestSnapshotData, String>> {
        let url = cr.url.clone();
        match cr.forge.as_str() {
            "github" => self.github.fetch_known(url, seen),
            "gitlab" => {
                let poll = self.gitlab_polls.lock().expect("GitLab polls").remove(&url);
                let known = (poll || !seen.is_empty()).then_some(seen);
                Box::pin(async move { gitlab::fetch(&self.glab, &url, known).await })
            }
            "gitea" | "forgejo" | "codeberg" => {
                Box::pin(async move {
                    // Observations are serialized by canonical URL. Keep CLI I/O
                    // outside the lock so unrelated watches can run concurrently.
                    let mut cache = {
                        let mut caches = self.review_caches.lock().expect("Gitea reviews");
                        caches.retain(|_, cache| cache.has_fresh_entries());
                        caches.remove(&url).unwrap_or_default()
                    };
                    let data = gitea::fetch(&self.tea, &url, seen, &mut cache).await?;
                    if data.snapshot.state == RequestState::Open && cache.has_fresh_entries() {
                        self.review_caches
                            .lock()
                            .expect("Gitea reviews")
                            .insert(url, cache);
                    }
                    Ok(data)
                })
            }
            _ => Box::pin(async { Err(INVALID_URL.into()) }),
        }
    }
}

impl GithubChangeRequests {
    fn fetch_known(
        &self,
        url: String,
        seen: Arc<HashSet<String>>,
    ) -> BoxFuture<'_, Result<ChangeRequestSnapshotData, String>> {
        Box::pin(async move {
            let pr = PullRequest::parse(&url).ok_or(INVALID_PR)?;
            let pauses = self.pauses.clone();
            if pauses.until(&pr.host).is_some() {
                return Err(format!("GitHub rate limit reached for {}.", pr.host));
            }
            if pr.host != "github.com" {
                self.authenticate(&pr.host).await?;
            }
            let program = self.program.clone();
            let failure = format!("Could not read {url}.");
            let fallback = failure.clone();
            tokio::task::spawn_blocking(move || {
                let gh = GhCli {
                    program: &program,
                    cwd: Path::new("."),
                    host: &pr.host,
                };
                read_pages(&pr, &seen, |query| pauses.graphql(&gh, query)).map_err(|error| {
                    match error {
                        ReadError::NoOutput if pauses.until(gh.host).is_some() => {
                            format!("GitHub rate limit reached for {}.", gh.host)
                        }
                        ReadError::NoOutput if gh.host == "github.com" => match gh.auth_state() {
                            ForgeAuthState::CliMissing => CLI_MISSING.into(),
                            ForgeAuthState::Unauthenticated => AUTH_FAILED.into(),
                            _ => failure,
                        },
                        ReadError::Graphql(message) => format!("{failure} {message}"),
                        _ => failure,
                    }
                })
            })
            .await
            .unwrap_or(Err(fallback))
        })
    }
}

fn check_state(status: &str) -> CheckState {
    match status {
        "SUCCESS" => CheckState::Passed,
        "EXPECTED" | "PENDING" => CheckState::Pending,
        "FAILURE" | "ERROR" | "TIMED_OUT" | "ACTION_REQUIRED" | "STARTUP_FAILURE" => {
            CheckState::Failed
        }
        _ => CheckState::Neutral,
    }
}

fn check(node: &Value) -> Option<Check> {
    let (name, state, url) = match node["__typename"].as_str()? {
        "CheckRun" => {
            let state = if node["status"].as_str()? == "COMPLETED" {
                check_state(node["conclusion"].as_str().unwrap_or_default())
            } else {
                CheckState::Pending
            };
            ("name", state, "detailsUrl")
        }
        "StatusContext" => ("context", check_state(node["state"].as_str()?), "targetUrl"),
        _ => return None,
    };
    Some(Check {
        id: node["id"].as_str()?.into(),
        name: node[name].as_str()?.into(),
        state,
        url: node[url]
            .as_str()
            .filter(|s| parse_http_url(s).is_ok())
            .map(str::to_owned),
    })
}

const CONTEXT_FIELDS: &str = "
    __typename
    ... on CheckRun {
        id databaseId name status conclusion detailsUrl startedAt completedAt
        checkSuite { workflowRun { databaseId workflow { name } } }
    }
    ... on StatusContext { id context state targetUrl createdAt }
";
const BATCH_MAX: usize = 25;

#[derive(Clone, Eq, Hash, PartialEq)]
enum Connection {
    Checks,
    Comments,
    Reviews,
    Threads,
    Inline(String),
}

impl Connection {
    fn fields(&self, cursor: Option<&str>) -> String {
        let after = cursor
            .map(|s| format!(", after: {}", Value::from(s)))
            .unwrap_or_default();
        let page = |name: &str, size: usize, fields: &str| {
            format!(
                "{name}(first: {size}{after}) {{ pageInfo {{ hasNextPage endCursor }} nodes {{ {fields} }} }}"
            )
        };
        match self {
            Self::Checks => page("contexts", 100, CONTEXT_FIELDS),
            Self::Comments => {
                // Issue comments are read backwards so we can stop at the last committed baseline.
                let before = cursor
                    .map(|s| format!(", before: {}", Value::from(s)))
                    .unwrap_or_default();
                format!(
                    "comments(last: 100{before}) {{ pageInfo {{ hasNextPage: hasPreviousPage endCursor: startCursor }} nodes {{ id url }} }}"
                )
            }
            Self::Reviews => page("reviews", 100, "id url submittedAt"),
            Self::Threads => page(
                "reviewThreads",
                20,
                "id comments(first: 10) { pageInfo { hasNextPage endCursor } nodes { id url publishedAt } }",
            ),
            Self::Inline(_) => page("comments", 100, "id url publishedAt"),
        }
    }

    fn selection(&self, pr: &PullRequest, cursor: &str) -> String {
        let fields = self.fields(Some(cursor));
        match self {
            Self::Checks => pr.selection(&format!(
                "headRefOid statusCheckRollup {{ state {fields} }}"
            )),
            Self::Inline(id) => format!(
                "node(id: {}) {{ ... on PullRequestReviewThread {{ {fields} }} }}",
                Value::from(id.as_str())
            ),
            _ => pr.selection(&fields),
        }
    }
}

struct Pages<'a> {
    data: ChangeRequestSnapshotData,
    seen: &'a HashSet<String>,
    rollup: String,
    pending: VecDeque<(Connection, String)>,
    cursors: HashSet<(Connection, String)>,
}

impl<'a> Pages<'a> {
    fn initial(pr: &Value, seen: &'a HashSet<String>) -> Option<Self> {
        let state = match pr["state"].as_str()? {
            "OPEN" => RequestState::Open,
            "MERGED" => RequestState::Merged,
            "CLOSED" => RequestState::Closed,
            _ => return None,
        };
        let checks = pr.get("statusCheckRollup")?;
        let rollup = if checks.is_null() {
            ""
        } else {
            checks["state"].as_str()?
        };
        let snapshot = ChangeRequestStatus {
            state,
            head_sha: pr["headRefOid"].as_str()?.into(),
            checks_state: check_state(rollup),
            checks: Vec::new(),
            review_decision: match pr.get("reviewDecision")? {
                Value::Null => None,
                decision => Some(decision.as_str()?.to_owned()),
            },
        };
        let mut pages = Self {
            data: ChangeRequestSnapshotData {
                snapshot,
                activity: Vec::new(),
            },
            seen,
            rollup: rollup.to_owned(),
            pending: VecDeque::new(),
            cursors: HashSet::new(),
        };
        if !checks.is_null() {
            pages.consume(Connection::Checks, pr)?;
        }
        for connection in [
            Connection::Comments,
            Connection::Reviews,
            Connection::Threads,
        ] {
            pages.consume(connection, pr)?;
        }
        Some(pages)
    }

    fn consume(&mut self, connection: Connection, source: &Value) -> Option<()> {
        let page = match &connection {
            Connection::Checks => {
                let rollup = &source["statusCheckRollup"];
                if source["headRefOid"] != self.data.snapshot.head_sha
                    || rollup["state"] != self.rollup
                {
                    // Do not combine checks from different commits or rollups.
                    return None;
                }
                &rollup["contexts"]
            }
            Connection::Comments | Connection::Inline(_) => &source["comments"],
            Connection::Reviews => &source["reviews"],
            Connection::Threads => &source["reviewThreads"],
        };
        let mut reached_baseline = false;
        for node in page["nodes"].as_array()? {
            let id = node["id"].as_str()?;
            let kind = match &connection {
                Connection::Checks => {
                    self.data.snapshot.checks.push(check(node)?);
                    continue;
                }
                Connection::Threads => {
                    self.consume(Connection::Inline(id.to_owned()), node)?;
                    continue;
                }
                Connection::Comments if self.seen.contains(id) => {
                    reached_baseline = true;
                    continue;
                }
                Connection::Comments => ActivityKind::Comment,
                Connection::Reviews => ActivityKind::Review,
                Connection::Inline(_) => ActivityKind::InlineComment,
            };
            let timestamp = match kind {
                ActivityKind::Review => Some("submittedAt"),
                ActivityKind::InlineComment => Some("publishedAt"),
                _ => None,
            };
            if let Some(field) = timestamp
                && node.get(field)?.as_str().is_none_or(str::is_empty)
            {
                continue;
            }
            let url = node["url"].as_str()?;
            parse_http_url(url).ok()?;
            self.data.activity.push(Activity {
                id: id.into(),
                url: url.into(),
                kind,
                message: None,
            });
        }
        let page_info = &page["pageInfo"];
        if page_info["hasNextPage"].as_bool()? && !reached_baseline {
            let cursor = page_info["endCursor"].as_str()?;
            let next = (connection, cursor.to_owned());
            if cursor.is_empty() || !self.cursors.insert(next.clone()) {
                return None;
            }
            self.pending.push_back(next);
        }
        Some(())
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ReadError {
    NoOutput,
    Invalid,
    Graphql(String),
}

fn read_pages(
    pr: &PullRequest,
    seen: &HashSet<String>,
    mut graphql: impl FnMut(&str) -> Option<Value>,
) -> Result<ChangeRequestSnapshotData, ReadError> {
    let mut read = |selections: &str| {
        let query = format!(
            "query PaseoWatchedChangeRequests {{\n  rateLimit {{ limit remaining resetAt }}\n{selections}\n}}"
        );
        let mut response = graphql(&query).ok_or(ReadError::NoOutput)?;
        if let Some(errors) = response.get("errors")
            && !errors.as_array().is_some_and(Vec::is_empty)
        {
            return Err(
                match errors[0]["message"].as_str().filter(|s| !s.is_empty()) {
                    Some(message) => ReadError::Graphql(message.into()),
                    None => ReadError::Invalid,
                },
            );
        }
        response
            .get_mut("data")
            .map(Value::take)
            .ok_or(ReadError::Invalid)
    };
    let initial = pr.selection(&format!(
        "state headRefOid reviewDecision statusCheckRollup {{ state {} }} {} {} {}",
        Connection::Checks.fields(None),
        Connection::Comments.fields(None),
        Connection::Reviews.fields(None),
        Connection::Threads.fields(None),
    ));
    let data = read(&format!("request0: {initial}"))?;
    let mut pages =
        Pages::initial(&data["request0"]["pullRequest"], seen).ok_or(ReadError::Invalid)?;
    while !pages.pending.is_empty() {
        let batch: Vec<_> = pages
            .pending
            .drain(..pages.pending.len().min(BATCH_MAX))
            .collect();
        let selections = batch
            .iter()
            .enumerate()
            .map(|(i, (connection, cursor))| {
                format!("request{i}: {}", connection.selection(pr, cursor))
            })
            .collect::<Vec<_>>()
            .join("\n");
        let data = read(&selections)?;
        for (i, (connection, _)) in batch.into_iter().enumerate() {
            let alias = &data[format!("request{i}")];
            let source = if matches!(connection, Connection::Inline(_)) {
                alias
            } else {
                &alias["pullRequest"]
            };
            pages
                .consume(connection, source)
                .ok_or(ReadError::Invalid)?;
        }
    }
    Ok(pages.data)
}

#[cfg(all(test, unix))]
fn fake_cli(dir: &Path, script: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("forge");
    std::fs::write(&path, format!("#!/bin/sh\n{script}")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const URL: &str = "https://github.com/org/app/pull/9";

    #[cfg(unix)]
    #[test]
    fn fake_cli_runs_the_supplied_script() {
        let dir = tempfile::tempdir().unwrap();
        let cli = fake_cli(dir.path(), "printf '%s' \"$1\"");
        let output = std::process::Command::new(cli)
            .arg("forge argument")
            .output()
            .unwrap();
        assert!(output.status.success());
        assert_eq!(output.stdout, b"forge argument");
    }

    #[tokio::test]
    async fn routes_before_validating_the_github_path() {
        let home = tempfile::tempdir().unwrap();
        let missing = home.path().join("missing-cli");
        let github = ForgeChangeRequests::new(missing.clone(), missing.clone(), missing);
        let cr = github
            .resolve("  HTTPS://GitHub.Com./Org/App/PULL/009/?a=b#comment  ")
            .await
            .unwrap();
        assert_eq!(cr.url, URL);
        assert_eq!(cr.forge, "github");
        assert_eq!(github.fetch(&cr).await.unwrap_err(), CLI_MISSING);
        assert_eq!(
            canonical_url("https://GH.example/a_b/B.C-D/pull/2147483647#last").unwrap(),
            "https://gh.example/a_b/b.c-d/pull/2147483647"
        );
        for url in [
            "not a URL",
            "https://a:b@github.com/o/r/pull/1",
            "ftp://github.com/o/r/pull/1",
            "https://github.com/o /r/pull/1",
        ] {
            assert_eq!(github.resolve(url).await.unwrap_err(), INVALID_URL, "{url}");
        }
        for url in [
            "http://github.com/o/r/pull/1",
            "https://github.com/o/r/pull/0",
            "https://github.com/o/r/pull/2147483648",
            "https://github.com/o/r/pull/9/files",
            "https://github.com/org/../pull/9",
            "https://github.com/o/r/issues/9",
        ] {
            assert_eq!(github.resolve(url).await.unwrap_err(), INVALID_PR, "{url}");
        }
        assert_eq!(
            github
                .resolve("https://Git.Corp./o/r/pull/7")
                .await
                .unwrap_err(),
            "Could not recognize a supported forge for host git.corp. Authenticate the forge CLI for this host first."
        );
        assert_eq!(
            github
                .resolve("https://git.corp/o/r/-/merge_requests/9")
                .await
                .unwrap_err(),
            "Could not recognize a supported forge for host git.corp. Authenticate the forge CLI for this host first."
        );
        for (input, forge, url) in [
            (
                "https://gitlab.com/a/b/c/-/merge_requests/9#note",
                "gitlab",
                "https://gitlab.com/a/b/c/-/merge_requests/9",
            ),
            (
                "https://gitea.com/O/R/pulls/9",
                "gitea",
                "https://gitea.com/o/r/pulls/9",
            ),
            (
                "https://codeberg.org/O/R/pulls/9",
                "codeberg",
                "https://codeberg.org/o/r/pulls/9",
            ),
        ] {
            let cr = github.resolve(input).await.unwrap();
            assert_eq!(cr.forge, forge);
            assert_eq!(cr.url, url);
        }
        assert!(
            github
                .resolve("https://gitlab.com/o/r/pull/9")
                .await
                .is_err()
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn routes_authenticated_hosts_and_matches_the_full_tea_base() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let program = home.path().join("forge");
        std::fs::write(
            &program,
            r#"#!/bin/sh
case "$*" in
    "auth status --hostname lab.example") exit 0 ;;
    "login list -o json") echo '[{"name":"work","url":"https://git.example:8888/src/"}]' ;;
    "api --login work -i /api/forgejo/v1/version") echo "HTTP/1.1 200 OK" ;;
    *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let router =
            ForgeChangeRequests::new(home.path().join("missing"), program.clone(), program);
        let mr = router
            .resolve("https://lab.example/o/r/-/merge_requests/3")
            .await
            .unwrap();
        assert_eq!(mr.forge, "gitlab");
        let pr = router
            .resolve("https://git.example:8888/src/O/R/pulls/3")
            .await
            .unwrap();
        assert_eq!(pr.forge, "forgejo");
        assert_eq!(pr.url, "https://git.example:8888/src/o/r/pulls/3");
        for base in [
            "https://git.example:8888",
            "https://git.example/src",
            "http://git.example:8888/src",
        ] {
            assert!(
                router
                    .resolve(&format!("{base}/o/r/pulls/3"))
                    .await
                    .is_err()
            );
        }
    }

    fn page(nodes: Value, next: Option<&str>) -> Value {
        json!({"nodes": nodes, "pageInfo": {"hasNextPage":next.is_some(),"endCursor":next}})
    }

    fn response() -> Value {
        json!({"data":{"request0":{"pullRequest":{
            "state":"OPEN", "headRefOid":"abc", "reviewDecision":"APPROVED",
            "statusCheckRollup": {"state":"FAILURE","contexts":page(json!([
                {"__typename":"CheckRun","id":"run","name":"Build","status":"COMPLETED","conclusion":"TIMED_OUT","detailsUrl":"https://ci/run"},
                {"__typename":"CheckRun","id":"test","name":"Test","status":"IN_PROGRESS","conclusion":"SUCCESS","detailsUrl":"file:///invalid"}
            ]),Some("ctx"))},
            "comments":page(json!([{"id":"issue","url":URL}]),Some("older")),
            "reviews":page(json!([{"id":"draft","url":URL,"submittedAt":null},
                                   {"id":"review","url":URL,"submittedAt":"today"}]),Some("reviews")),
            "reviewThreads":page(json!([{"id":"t","comments":page(json!([
                {"id":"hidden","url":URL,"publishedAt":null}, {"id":"line","url":URL,"publishedAt":"today"}
            ]),Some("inline"))}]),Some("threads"))
        }}}})
    }

    #[test]
    fn reads_all_connections_in_page_order_and_filters_drafts() {
        let pr = PullRequest::parse(URL).unwrap();
        let mut calls = 0;
        let data = read_pages(&pr, &HashSet::new(), |query| {
            calls += 1;
            if calls == 1 {
                assert!(query.contains("request0: repository(owner: \"org\", name: \"app\")"));
                assert!(query.contains("pullRequest(number: 9)"));
                assert!(query.contains("hasNextPage: hasPreviousPage endCursor: startCursor"));
                return Some(response());
            }
            assert_eq!(calls, 2);
            assert!(query.contains("contexts(first: 100, after: \"ctx\")"));
            assert!(query.contains("comments(last: 100, before: \"older\")"));
            assert!(query.contains("reviews(first: 100, after: \"reviews\")"));
            assert!(query.contains("request3: node(id: \"t\")"));
            assert!(query.contains("comments(first: 100, after: \"inline\")"));
            assert!(query.contains("reviewThreads(first: 20, after: \"threads\")"));
            Some(json!({"data":{
                "request0":{"pullRequest":{"headRefOid":"abc","statusCheckRollup":{"state":"FAILURE",
                    "contexts":page(json!([{"__typename":"StatusContext","id":"c","context":"lint","state":"SUCCESS","targetUrl":"http://build/"}]),None)}}},
                "request1":{"pullRequest":{"comments":page(json!([{"id":"older","url":URL}]),None)}},
                "request2":{"pullRequest":{"reviews":page(json!([]),None)}},
                "request3":{"comments":page(json!([{"id":"later","url":URL,"publishedAt":"today"}]),None)},
                "request4":{"pullRequest":{"reviewThreads":page(json!([]),None)}}
            }}))
        }).unwrap();
        assert_eq!(calls, 2);
        assert_eq!(data.snapshot.state, RequestState::Open);
        assert_eq!(data.snapshot.head_sha, "abc");
        assert_eq!(data.snapshot.review_decision.as_deref(), Some("APPROVED"));
        assert_eq!(data.snapshot.checks_state, CheckState::Failed);
        let checks = data.snapshot.checks;
        assert_eq!(checks.len(), 3);
        assert_eq!(checks[0].state, CheckState::Failed);
        assert_eq!(checks[0].url.as_deref(), Some("https://ci/run"));
        assert_eq!(checks[1].state, CheckState::Pending);
        assert_eq!(checks[1].url, None);
        assert_eq!(checks[2].state, CheckState::Passed);
        assert_eq!(checks[2].name, "lint");
        assert_eq!(
            data.activity
                .iter()
                .map(|a| (a.id.as_str(), a.kind))
                .collect::<Vec<_>>(),
            [
                ("issue", ActivityKind::Comment),
                ("review", ActivityKind::Review),
                ("line", ActivityKind::InlineComment),
                ("older", ActivityKind::Comment),
                ("later", ActivityKind::InlineComment)
            ]
        );
    }

    #[test]
    fn known_issue_comment_stops_paging_and_errors_discard_partial_results() {
        let pr = PullRequest::parse(URL).unwrap();
        let mut data = response();
        let node = &mut data["data"]["request0"]["pullRequest"];
        node["statusCheckRollup"] = Value::Null;
        node["reviews"] = page(json!([]), None);
        node["reviewThreads"] = page(json!([]), None);
        let seen = HashSet::from(["issue".to_owned()]);
        let mut replies = [data.clone()].into_iter();
        let result = read_pages(&pr, &seen, |_| replies.next()).unwrap();
        assert_eq!(result.snapshot.checks_state, CheckState::Neutral);
        assert!(result.activity.is_empty());
        assert!(read_pages(&pr, &HashSet::new(), |_| Some(data.clone())).is_err()); // repeated cursor
        data["errors"] = json!([{"message":"query failed"}]);
        assert_eq!(
            read_pages(&pr, &seen, |_| Some(data.clone())).unwrap_err(),
            ReadError::Graphql("query failed".into())
        );
        assert!(
            read_pages(&pr, &seen, |_| Some(
                json!({"data":{"request0":{"pullRequest":null}}})
            ))
            .is_err()
        );
        let mut replies = [
            response(),
            json!({"data":{"request0":{"pullRequest":{"headRefOid":"def",
            "statusCheckRollup":{"state":"FAILURE","contexts":page(json!([]),None)}}}}}),
        ]
        .into_iter();
        assert!(read_pages(&pr, &seen, |_| replies.next()).is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn uses_the_injected_program_and_caches_the_host_probe() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let program = home.path().join("fixture");
        std::fs::write(
            &program,
            r#"#!/bin/sh
case "$*" in
    "api --hostname git.corp --silent user") echo probe >> "$0.probes" ;;
    "api graphql -f query=query PaseoWatchedChangeRequests"*"--hostname git.corp")
        echo '{"errors":[{"message":"query failed"}]}' ;;
    *) exit 1 ;;
esac
"#,
        )
        .unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let github = ForgeChangeRequests::new(program, PathBuf::new(), PathBuf::new());
        let url = "https://git.corp/o/r/pull/7";
        assert_eq!(
            github
                .resolve("https://git.corp/o/r/-/merge_requests/9")
                .await
                .unwrap_err(),
            INVALID_PR
        );
        let cr = github.resolve(url).await.unwrap();
        github.resolve(url).await.unwrap();
        assert_eq!(
            github.fetch(&cr).await.unwrap_err(),
            format!("Could not read {url}. query failed")
        );
        assert_eq!(
            std::fs::read_to_string(home.path().join("fixture.probes")).unwrap(),
            "probe\n"
        );
        let public = github.resolve(URL).await.unwrap();
        assert_eq!(github.fetch(&public).await.unwrap_err(), AUTH_FAILED);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn exhausted_graphql_and_cli_errors_pause_other_watches_on_the_same_host() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let program = home.path().join("fixture");
        std::fs::write(&program, r#"#!/bin/sh
echo "$GH_HOST $2" >> "$0.calls"
case "$GH_HOST $2" in
    "github.com graphql") echo '{"data":{"rateLimit":{"remaining":0,"resetAt":"2099-01-01T00:00:00Z"},"request0":{"pullRequest":{"state":"OPEN","headRefOid":"abc","statusCheckRollup":null,"reviewDecision":null,"comments":{"nodes":[],"pageInfo":{"hasNextPage":false}},"reviews":{"nodes":[],"pageInfo":{"hasNextPage":false}},"reviewThreads":{"nodes":[],"pageInfo":{"hasNextPage":false}}}}}}' ;;
    "git.corp graphql") echo 'gh: API rate limit exceeded' >&2; exit 1 ;;
    "git.corp rate_limit") echo '{"resources":{"graphql":{"reset":4070908800}}}' ;;
esac
"#).unwrap();
        std::fs::set_permissions(&program, std::fs::Permissions::from_mode(0o755)).unwrap();
        let github = ForgeChangeRequests::new(program, PathBuf::new(), PathBuf::new());
        for host in ["github.com", "git.corp"] {
            let first = github
                .resolve(&format!("https://{host}/o/r/pull/1"))
                .await
                .unwrap();
            assert!(github.paused_until(&first).is_none());
            let result = github.fetch(&first).await;
            assert_eq!(result.is_ok(), host == "github.com", "{result:?}");
            let other = github
                .resolve(&format!("https://{host}/o/r/pull/2"))
                .await
                .unwrap();
            assert!(
                github.paused_until(&other).unwrap()
                    > tokio::time::Instant::now() + Duration::from_secs(3600)
            );
            assert!(
                github
                    .fetch(&other)
                    .await
                    .unwrap_err()
                    .contains("rate limit")
            );
        }
        assert_eq!(
            std::fs::read_to_string(home.path().join("fixture.calls")).unwrap(),
            "github.com graphql\ngit.corp --hostname\ngit.corp graphql\ngit.corp rate_limit\n"
        );
    }
}
