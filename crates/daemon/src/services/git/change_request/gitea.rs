//! Gitea-family change requests use the login for the exact installation URL.
use super::super::gitea::{StatusPoll, Tea, check_sources, encode, probe_brand, repo_path};
use super::{
    Activity, ActivityKind, ChangeRequestSnapshotData, ChangeRequestStatus, Check, CheckState,
    RequestState, parse_http_url,
};
use serde_json::Value;
use std::{
    collections::{HashMap, HashSet},
    path::Path,
    sync::Arc,
    time::{Duration, Instant},
};

const INVALID: &str = "Enter a Gitea, Forgejo, or Codeberg pull request URL.";

impl super::ResolvedChangeRequest {
    pub(crate) fn gitea_paused_until(&self) -> Option<tokio::time::Instant> {
        match self.forge.as_str() {
            "gitea" | "forgejo" | "codeberg" => {
                StatusPoll::deferred_until(&Pull::parse(&self.url).ok()?.base).map(Into::into)
            }
            _ => None,
        }
    }

    pub(crate) fn gitea_deferred(&self, error: &str) -> bool {
        matches!(self.forge.as_str(), "gitea" | "forgejo" | "codeberg")
            && (error.starts_with("Gitea rate limit reached for ")
                || error == "Gitea API returned HTTP 429")
    }
}

struct Pull {
    base: String,
    owner: String,
    repo: String,
    number: i32,
}

impl Pull {
    fn parse(input: &str) -> Result<Self, String> {
        let url = parse_http_url(input).map_err(|_| INVALID)?;
        if input.contains(char::is_whitespace)
            || input.contains('\\')
            || !url.username().is_empty()
            || url.password().is_some()
            || (matches!(url.host_str(), Some("codeberg.org" | "gitea.com"))
                && url.scheme() != "https")
        {
            return Err(INVALID.into());
        }
        let mut parts: Vec<_> = url.path().split('/').filter(|s| !s.is_empty()).collect();
        if parts.last().is_some_and(|s| {
            matches!(
                s.to_ascii_lowercase().as_str(),
                "commits" | "files" | "checks"
            )
        }) {
            parts.pop();
        }
        let number = parts
            .pop()
            .filter(|s| s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse::<i32>().ok())
            .filter(|n| *n > 0)
            .ok_or(INVALID)?;
        if !parts.pop().is_some_and(|s| s.eq_ignore_ascii_case("pulls")) {
            return Err(INVALID.into());
        }
        let segment = |s: &str| {
            if s.contains('%') || matches!(s, "." | "..") {
                Err(INVALID)
            } else {
                Ok(s.to_ascii_lowercase())
            }
        };
        let repo = segment(parts.pop().ok_or(INVALID)?)?;
        let owner = segment(parts.pop().ok_or(INVALID)?)?;
        let mut base = url.origin().ascii_serialization();
        for part in parts {
            base.push('/');
            base.push_str(part);
        }
        Ok(Self {
            base,
            owner,
            repo,
            number,
        })
    }

    fn url(&self) -> String {
        format!(
            "{}/{}/{}/pulls/{}",
            self.base, self.owner, self.repo, self.number
        )
    }

    fn login(&self, tea: &Tea<'_>) -> Result<String, String> {
        let logins: Vec<Value> = tea.json(&["login", "list", "-o", "json"])?;
        logins
            .iter()
            .find_map(|login| {
                let name = login["name"].as_str().filter(|s| !s.is_empty())?;
                let base = super::super::gitea::installation_base(login["url"].as_str()?)?;
                (base == self.base).then(|| name.to_owned())
            })
            .ok_or_else(|| format!("No tea login for {}", self.base))
    }
}

pub(super) fn canonical(url: &str) -> Result<String, String> {
    Ok(Pull::parse(url)?.url())
}

pub(super) async fn resolve_forge(program: &Path, url: &str) -> Option<String> {
    let pull = Pull::parse(url).ok()?;
    let program = program.to_owned();
    tokio::task::spawn_blocking(move || {
        let tea = Tea {
            program: &program,
            cwd: Path::new("."),
        };
        let login = pull.login(&tea).ok()?;
        Some(probe_brand(&tea, &login).to_owned())
    })
    .await
    .ok()
    .flatten()
}

const REVIEW_TTL: Duration = Duration::from_secs(300);

struct ReviewComments {
    count: u64,
    fetched_at: Instant,
    items: Vec<Activity>,
}

#[derive(Default)]
pub(super) struct ReviewCache(HashMap<u64, ReviewComments>);

impl ReviewCache {
    pub(super) fn has_fresh_entries(&self) -> bool {
        self.0
            .values()
            .any(|entry| entry.fetched_at.elapsed() < REVIEW_TTL)
    }
}

pub(super) async fn fetch(
    program: &Path,
    url: &str,
    seen: Arc<HashSet<String>>,
    cache: &mut ReviewCache,
) -> Result<ChangeRequestSnapshotData, String> {
    let pull = Pull::parse(url)?;
    let program = program.to_owned();
    let mut reviews = std::mem::take(cache);
    let (snapshot, updated) = crate::services::change_requests::spawn_poll_blocking(move || {
        let tea = Tea {
            program: &program,
            cwd: Path::new("."),
        };
        let poll = StatusPoll::begin(&pull.base)?;
        let login = pull.login(&tea)?;
        let tea = tea.status_read(&poll);
        let repo = repo_path(&pull.owner, &pull.repo);
        let api = |path: &str| tea.api::<Value>(&login, &format!("{repo}/{path}"));
        let number = pull.number;
        let pr = api(&format!("pulls/{number}"))?;
        let url = pull.url();
        let web = text(&pr, "html_url").unwrap_or(&url);
        if pr["number"] != number || canonical(web)? != url {
            return Err("Tea returned a pull request that does not match the watch URL.".into());
        }
        let head_sha = text(&pr["head"], "sha").ok_or("Missing Gitea pull request head SHA")?;
        let state = match text(&pr, "state")
            .ok_or("Missing Gitea PR state")?
            .to_ascii_lowercase()
            .as_str()
        {
            _ if pr["merged"] == true || !pr["merged_at"].is_null() => RequestState::Merged,
            "merged" => RequestState::Merged,
            "open" => RequestState::Open,
            _ => RequestState::Closed,
        };
        let statuses = pages(
            &api,
            &format!("commits/{}/status", encode(head_sha)),
            "statuses",
        )?;
        let tasks = pages(&api, "actions/tasks", "workflow_runs")?;
        let checks = checks(&statuses, &tasks, head_sha);
        let checks_state = [CheckState::Failed, CheckState::Pending, CheckState::Passed]
            .into_iter()
            .find(|state| checks.iter().any(|check| check.state == *state))
            .unwrap_or(CheckState::Neutral);
        let mut activity = Vec::new();
        for item in pages(&api, &format!("issues/{number}/comments"), "")? {
            if item.get("type").is_none() || item["type"] == "comment" {
                activity.push(event(&item, web, ActivityKind::Comment)?);
            }
        }
        for review in pages(&api, &format!("pulls/{number}/reviews"), "")? {
            let review_state = text(&review, "state").ok_or("Missing Gitea review state")?;
            if matches!(
                review_state.trim().to_ascii_uppercase().as_str(),
                "PENDING" | "REQUEST_REVIEW"
            ) {
                continue;
            }
            activity.push(event(&review, web, ActivityKind::Review)?);
            let id = review["id"].as_u64().ok_or("Missing Gitea review id")?;
            let count = review["comments_count"].as_u64().unwrap_or_default();
            if count == 0 {
                reviews.0.remove(&id);
                continue;
            }
            if state == RequestState::Open
                && let Some(cached) = reviews.0.get(&id)
                && cached.count == count
                && cached.fetched_at.elapsed() < REVIEW_TTL
                && cached.items.iter().all(|item| seen.contains(&item.id))
            {
                activity.extend_from_slice(&cached.items);
                continue;
            }
            let path = format!("pulls/{number}/reviews/{id}/comments");
            let items = pages(&api, &path, "")?
                .iter()
                .map(|comment| event(comment, web, ActivityKind::InlineComment))
                .collect::<Result<Vec<_>, _>>()?;
            activity.extend_from_slice(&items);
            reviews.0.insert(
                id,
                ReviewComments {
                    count,
                    fetched_at: Instant::now(),
                    items,
                },
            );
        }
        let data = ChangeRequestSnapshotData {
            snapshot: ChangeRequestStatus {
                state,
                head_sha: head_sha.to_owned(),
                checks_state,
                checks,
                review_decision: None,
            },
            activity,
        };
        poll.success();
        Ok::<_, String>((data, reviews))
    })
    .await
    .map_err(|err| err.to_string())??;
    *cache = updated;
    Ok(snapshot)
}

fn pages(
    api: &impl Fn(&str) -> Result<Value, String>,
    path: &str,
    key: &str,
) -> Result<Vec<Value>, String> {
    let mut items = Vec::new();
    let mut seen_pages = HashSet::new();
    let tasks = key == "workflow_runs";
    for page in 1.. {
        let mut response = match api(&format!("{path}?limit=50&page={page}")) {
            Err(e)
                if tasks
                    && page == 1
                    && matches!(
                        e.as_str(),
                        "Gitea API returned HTTP 403"
                            | "Gitea API returned HTTP 404"
                            | "Gitea API returned HTTP 501"
                    ) =>
            {
                break;
            }
            result => result?,
        };
        let total = response["total_count"].as_u64();
        let data = if key.is_empty() {
            &mut response
        } else {
            if !response.is_object() {
                return Err("Invalid Gitea check response".into());
            }
            &mut response[key]
        };
        if data.is_null() {
            break;
        }
        let rows = data.as_array_mut().ok_or("Invalid Gitea list")?;
        let count = rows.len();
        if let Some(first) = rows.first()
            && !seen_pages.insert(first["id"].as_u64())
        {
            return Err("Overlapping Gitea pages".into());
        }
        items.append(rows);
        // Review comments are returned in one response even when limit is supplied.
        if path.contains("/reviews/") && path.ends_with("/comments") {
            break;
        }
        if count < 50 || (tasks && (page == 5 || total.is_some_and(|n| n <= items.len() as u64))) {
            break;
        }
    }
    Ok(items)
}

fn text<'a>(data: &'a Value, field: &str) -> Option<&'a str> {
    data[field].as_str().filter(|s| !s.is_empty())
}

fn event(item: &Value, web: &str, kind: ActivityKind) -> Result<Activity, String> {
    let id = item["id"].as_u64().ok_or("Missing Gitea activity id")?;
    let (prefix, anchor) = match kind {
        ActivityKind::InlineComment => ("inline", "issuecomment"),
        ActivityKind::Review => ("review", "pullrequestreview"),
        _ => ("comment", "issuecomment"),
    };
    Ok(Activity {
        id: format!("{prefix}:{id}"),
        kind,
        url: text(item, "html_url")
            .map(str::to_owned)
            .unwrap_or_else(|| format!("{web}#{anchor}-{id}")),
        message: None,
    })
}

fn checks(statuses: &[Value], tasks: &[Value], sha: &str) -> Vec<Check> {
    let mut checks = Vec::new();
    for (item, task) in check_sources(statuses, tasks, sha) {
        let Some(id) = item["id"].as_u64() else {
            continue;
        };
        let Some(raw) = text(item, "status") else {
            continue;
        };
        let (prefix, name, link) = if task {
            let name = ["name", "display_title", "workflow_id"]
                .into_iter()
                .find_map(|k| text(item, k));
            (
                "action",
                name.map(str::to_owned)
                    .unwrap_or_else(|| format!("actions-{id}")),
                "url",
            )
        } else {
            (
                "status",
                text(item, "context")
                    .map(str::to_owned)
                    .unwrap_or_else(|| format!("status-{id}")),
                "target_url",
            )
        };
        let state = match raw.to_ascii_lowercase().as_str() {
            "success" => CheckState::Passed,
            "failure" | "error" => CheckState::Failed,
            "warning" if !task => CheckState::Failed,
            "failed" if task => CheckState::Failed,
            "cancelled" | "canceled" | "skipped" => CheckState::Neutral,
            "pending" | "running" => CheckState::Pending,
            _ if task => CheckState::Pending,
            _ => CheckState::Neutral,
        };
        checks.push(Check {
            id: format!("{prefix}:{id}"),
            name,
            state,
            url: text(item, link)
                .filter(|s| parse_http_url(s).is_ok())
                .map(str::to_owned),
        });
    }
    checks
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preserves_installation_and_rejects_unsafe_urls() {
        assert_eq!(
            canonical("http://Git.Example:8080/Tea/O/R/pulls/007/files#diff").unwrap(),
            "http://git.example:8080/Tea/o/r/pulls/7"
        );
        for url in [
            "http://codeberg.org/a/b/pulls/1",
            "https://user@host/a/b/pulls/1",
            "https://host/a/b/pulls/0",
            "https://host/a/b%2Fc/pulls/1",
            "https://host/a/b b/pulls/1",
        ] {
            assert!(canonical(url).is_err());
        }
    }

    #[test]
    fn filters_tasks_by_head_and_keeps_status_and_action_ids_distinct() {
        let result = checks(
            &[json!({"id": 1, "status": "warning"})],
            &[
                json!({"id": 1, "status": "queued", "head_sha": "abc"}),
                json!({"id": 2, "status": "success", "head_sha": "def"}),
            ],
            "abc",
        );
        assert_eq!(result.len(), 2);
        assert_eq!(result[0].id, "status:1");
        assert_eq!(result[0].state, CheckState::Failed);
        assert_eq!(result[1].id, "action:1");
        assert_eq!(result[1].state, CheckState::Pending);
        let review = event(
            &json!({"id": 1}),
            "https://host/a/b/pulls/1",
            ActivityKind::Review,
        )
        .unwrap();
        assert_eq!(review.id, "review:1");
        assert_eq!(review.url, "https://host/a/b/pulls/1#pullrequestreview-1");
    }

    #[test]
    fn only_native_jobs_of_covered_runs_are_removed() {
        let statuses = [
            "https://git.test/o/r/actions/runs/42/jobs/1?log",
            "/o/r/actions/runs/42/jobs/2/",
            "https://external.test/o/r/actions/runs/42/jobs/1",
            "/o/r/actions/runs/7/jobs/1",
            "/o/r/actions/runs/42",
            "",
        ]
        .into_iter()
        .enumerate()
        .map(|(id, url)| json!({"id":id,"status":"failure","target_url":url}))
        .collect::<Vec<_>>();
        let task = json!({"id":8,"head_sha":"a","status":"failure","run_number":7,
            "url":"https://git.test/o/r/actions/runs/42"});
        let result = checks(&statuses, &[task.clone(), task], "a");
        let ids: Vec<_> = result.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(
            ids,
            ["status:2", "status:3", "status:4", "status:5", "action:8"]
        );
    }

    #[cfg(unix)]
    fn review_cli(dir: &Path) -> std::path::PathBuf {
        super::super::fake_cli(
            dir,
            r#"
if [ "$1" = login ]; then
    echo '[{"name":"work","url":"https://codeberg.org"}]'
    exit 0
fi
case "${5%%\?*}" in
    repos/o/r/pulls/7) echo '{"number":7,"state":"open","head":{"sha":"abc"}}' ;;
    */status|*/tasks) echo '{}' ;;
    */reviews) echo '[{"id":4,"state":"APPROVED","comments_count":1},{"id":5,"state":"PENDING","comments_count":1},{"id":6,"state":"COMMENT","comments_count":0}]' ;;
    */reviews/*/comments)
        echo "${5%%\?*}" >> "$0.calls"
        echo '[{"id":9}]' ;;
    */issues/7/comments) echo '[]' ;;
    *) exit 1 ;;
esac
"#,
        )
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn unchanged_reviews_reuse_known_comments_and_skip_empty_reviews() {
        let dir = tempfile::tempdir().unwrap();
        let cli = review_cli(dir.path());
        let url = "https://codeberg.org/o/r/pulls/7";
        let mut cache = ReviewCache::default();
        let first = fetch(&cli, url, Arc::default(), &mut cache).await.unwrap();
        let seen = first.activity.iter().map(|item| item.id.clone()).collect();
        let next = fetch(&cli, url, Arc::new(seen), &mut cache).await.unwrap();
        assert_eq!(next.activity[1].id, "inline:9");
        assert_eq!(
            std::fs::read_to_string(cli.with_extension("calls")).unwrap(),
            "repos/o/r/pulls/7/reviews/4/comments\n"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn paused_origin_only_defers_rate_limit_errors() {
        use super::super::super::gitea::{StatusPoll, Tea};
        use crate::services::change_requests::ResolvedChangeRequest;
        let dir = tempfile::tempdir().unwrap();
        let cli = super::super::fake_cli(
            dir.path(),
            "printf 'HTTP/1.1 429 Too Many Requests\\nretry-after: 60\\n\\n'",
        );
        let base = "https://deferred-450.example/prefix";
        let poll = StatusPoll::begin(base).unwrap();
        let tea = Tea {
            program: &cli,
            cwd: dir.path(),
        };
        assert!(
            tea.status_read(&poll)
                .api::<Value>("login", "/repos/o/r")
                .is_err()
        );
        let cr = ResolvedChangeRequest {
            forge: "gitea".into(),
            url: format!("{base}/o/r/pulls/1"),
        };
        assert!(cr.gitea_paused_until().is_some());
        for error in [
            "Gitea rate limit reached for https://deferred-450.example.",
            "Gitea API returned HTTP 429",
        ] {
            assert!(cr.gitea_deferred(error), "{error}");
        }
        for error in ["Gitea API returned HTTP 404", "tea api failed"] {
            assert!(!cr.gitea_deferred(error), "{error}");
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn rate_limit_without_status_line_is_deferred() {
        use super::super::super::gitea::{StatusPoll, Tea};
        use crate::services::change_requests::ResolvedChangeRequest;
        let dir = tempfile::tempdir().unwrap();
        let cli = super::super::fake_cli(dir.path(), "echo 'Too Many Requests' >&2\nexit 1");
        let base = "https://rate-limit-497.example";
        let poll = StatusPoll::begin(base).unwrap();
        let tea = Tea {
            program: &cli,
            cwd: dir.path(),
        };
        let error = tea
            .status_read(&poll)
            .api::<Value>("login", "/repos/o/r")
            .unwrap_err();
        let cr = ResolvedChangeRequest {
            forge: "gitea".into(),
            url: format!("{base}/o/r/pulls/1"),
        };
        assert!(cr.gitea_deferred(&error), "{error}");
        assert!(cr.gitea_paused_until().is_some());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn submitted_review_includes_inline_comment() {
        let dir = tempfile::tempdir().unwrap();
        let cli = review_cli(dir.path());
        let url = "https://codeberg.org/o/r/pulls/7";
        let data = fetch(&cli, url, Arc::default(), &mut ReviewCache::default())
            .await
            .unwrap();
        assert_eq!(data.activity.len(), 3);
        assert_eq!(data.activity[1].id, "inline:9");
        assert_eq!(data.activity[1].kind, ActivityKind::InlineComment);
        assert_eq!(data.activity[1].url, format!("{url}#issuecomment-9"));
    }
}
