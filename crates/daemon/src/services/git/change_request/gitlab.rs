//! GitLab merge request observations via glab.
use super::{
    Activity, ActivityKind, Arc, ChangeRequestSnapshotData, ChangeRequestStatus, Check, CheckState,
    Duration, ForgeAuthState, HashSet, Path, RequestState, Value, parse_http_url, run_bounded,
};
use serde::{Deserialize, de::DeserializeOwned};

const INVALID: &str = "Enter a GitLab merge request URL.";

struct MergeRequest {
    origin: String,
    host: String,
    hostname: String,
    project: String,
    iid: i32,
}

impl MergeRequest {
    fn parse(input: &str) -> Result<Self, String> {
        let url = parse_http_url(input).map_err(|_| INVALID)?;
        let hostname = url.host_str().ok_or(INVALID)?.trim_end_matches('.');
        if input.contains(char::is_whitespace)
            || !url.username().is_empty()
            || url.password().is_some()
            || hostname.is_empty()
            || (hostname == "gitlab.com" && url.scheme() != "https")
        {
            return Err(INVALID.into());
        }
        let host = match url.port() {
            Some(port) => format!("{hostname}:{port}"),
            None => hostname.to_owned(),
        };
        let mut parts: Vec<_> = url.path().split('/').filter(|s| !s.is_empty()).collect();
        if parts.last().is_some_and(|tab| {
            matches!(
                tab.to_ascii_lowercase().as_str(),
                "diffs" | "commits" | "pipelines" | "builds" | "reports"
            )
        }) {
            parts.pop();
        }
        let number = parts.pop().ok_or(INVALID)?;
        let iid = number.parse::<i32>().map_err(|_| INVALID)?;
        if iid < 1
            || !number.bytes().all(|b| b.is_ascii_digit())
            || !parts
                .pop()
                .ok_or(INVALID)?
                .eq_ignore_ascii_case("merge_requests")
        {
            return Err(INVALID.into());
        }
        if parts.last() == Some(&"-") {
            parts.pop();
        }
        if parts.len() < 2
            || parts.iter().any(|s| {
                *s == "-"
                    || !s
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            })
        {
            return Err(INVALID.into());
        }
        Ok(Self {
            origin: format!("{}://{host}", url.scheme()),
            host,
            hostname: hostname.to_owned(),
            project: parts.join("/"),
            iid,
        })
    }

    fn url(&self) -> String {
        format!(
            "{}/{}/-/merge_requests/{}",
            self.origin, self.project, self.iid
        )
    }
}

pub(super) fn canonical(url: &str) -> Result<String, String> {
    Ok(MergeRequest::parse(url)?.url())
}

pub(super) async fn authenticated(program: &Path, host: &str) -> bool {
    let program = program.to_owned();
    let host = host.to_owned();
    tokio::task::spawn_blocking(move || {
        super::super::gitlab::auth_state(&program, Path::new("."), &host)
            == ForgeAuthState::Authenticated
    })
    .await
    .unwrap_or(false)
}

const UNAUTHORIZED: &str = "glab api failed: HTTP 401";
const FORBIDDEN: &str = "glab api failed: HTTP 403";
const NOT_FOUND: &str = "glab api failed: HTTP 404";

struct Api<'a> {
    program: &'a Path,
    host: &'a str,
}

impl Api<'_> {
    fn config(&self, key: &str, ignore_override: bool) -> String {
        let mut env = vec![("GLAB_CHECK_UPDATE", "false"), ("GITLAB_HOST", self.host)];
        if ignore_override {
            env.push(("GITLAB_API_HOST", ""));
        }
        run_bounded(
            self.program,
            &["config", "get", key, "--host", self.host],
            Path::new("."),
            &env,
            None,
            Duration::from_secs(30),
        )
        .ok()
        .filter(|out| out.success)
        .map(|out| out.stdout.trim().to_owned())
        .unwrap_or_default()
    }

    fn api_prefix(&self) -> String {
        if self.host == "gitlab.com" {
            return String::new();
        }
        let folder = self.config("subfolder", false);
        let folder = folder.trim_matches('/');
        if !folder.is_empty() {
            return folder.to_owned();
        }
        let mut host = self.config("api_host", false);
        if !host.contains("://") {
            host.insert_str(0, "https://");
        }
        parse_http_url(&host)
            .map(|url| url.path().trim_matches('/').to_owned())
            .unwrap_or_default()
    }

    fn initial(&self, request: &MergeRequest) -> Result<(String, String, Metadata), String> {
        let prefix = self.api_prefix();
        let path = request
            .project
            .strip_prefix(&format!("{prefix}/"))
            .filter(|path| path.contains('/'))
            .unwrap_or(&request.project);
        let project = path.replace('/', "%2F");
        let endpoint = format!("projects/{project}/merge_requests/{}", request.iid);
        let (mr, _) = self.get::<Metadata>(&endpoint)?;
        Ok((project, endpoint, mr))
    }

    fn approval_count(&self, endpoint: &str) -> Option<String> {
        let (data, _) = self.get::<Value>(&format!("{endpoint}/approvals")).ok()?;
        let required = data["approvals_required"].as_u64()?;
        let remaining = data["approvals_left"].as_u64()?;
        let given = required.saturating_sub(remaining);
        (required > 0).then(|| format!(" ({given}/{required} approvals)"))
    }

    fn get<T: DeserializeOwned>(&self, endpoint: &str) -> Result<(T, Option<String>), String> {
        let mut args = vec!["api"];
        if !self.host.contains(':') {
            args.extend(["--hostname", self.host]);
        }
        args.extend(["-i", endpoint]);
        let output = run_bounded(
            self.program,
            &args,
            Path::new("."),
            &[("GLAB_CHECK_UPDATE", "false"), ("GITLAB_HOST", self.host)],
            None,
            Duration::from_secs(30),
        )
        .map_err(|err| format!("glab api failed: {err}"))?;
        let raw = output.stdout.trim();
        if raw.starts_with("HTTP/") {
            match raw
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
            {
                Some("401") => return Err(UNAUTHORIZED.into()),
                Some("403") => return Err(FORBIDDEN.into()),
                Some("404") => return Err(NOT_FOUND.into()),
                _ => {}
            }
        }
        let (headers, body) = if raw.starts_with("HTTP/") {
            raw.split_once("\r\n\r\n")
                .or_else(|| raw.split_once("\n\n"))
                .ok_or("Invalid glab HTTP response")?
        } else {
            ("", raw)
        };
        if !output.success {
            return Err(format!("glab api failed for {endpoint}"));
        }
        let next = headers
            .lines()
            .filter_map(|line| line.split_once(':'))
            .find(|(key, _)| key.eq_ignore_ascii_case("x-next-page"))
            .map(|(_, value)| value.trim().to_owned());
        let data =
            serde_json::from_str(body).map_err(|err| format!("Invalid GitLab response: {err}"))?;
        Ok((data, next))
    }

    fn list<T: DeserializeOwned>(&self, endpoint: &str) -> Result<Vec<T>, String> {
        let mut items = Vec::new();
        let mut page = 1u32;
        loop {
            let (batch, next) =
                self.get::<Vec<T>>(&format!("{endpoint}?per_page=100&page={page}"))?;
            let full = batch.len() == 100;
            items.extend(batch);
            page = match next.as_deref() {
                Some("") => break,
                Some(value) => value
                    .parse::<u32>()
                    .ok()
                    .filter(|n| *n > page)
                    .ok_or("Invalid GitLab pagination header")?,
                None if full => page.checked_add(1).ok_or("Too many GitLab pages")?,
                None => break,
            };
        }
        Ok(items)
    }
}

#[derive(Deserialize)]
struct Metadata {
    iid: Option<i32>,
    state: String,
    merged_at: Option<String>,
    sha: Option<String>,
    diff_refs: Option<Value>,
    web_url: Option<String>,
    head_pipeline: Option<Pipeline>,
    target_project_id: Option<u64>,
}

#[derive(Deserialize)]
struct Pipeline {
    id: u64,
    project_id: Option<u64>,
    status: String,
    web_url: Option<String>,
}

#[derive(Deserialize)]
struct Job {
    id: u64,
    name: String,
    status: String,
    #[serde(default)]
    allow_failure: bool,
    web_url: Option<String>,
}

fn check_state(status: &str, allow_failure: bool) -> CheckState {
    match status.to_ascii_lowercase().as_str() {
        "failed" | "manual" if allow_failure => CheckState::Neutral,
        "failed" => CheckState::Failed,
        "success" | "passed" => CheckState::Passed,
        "manual"
        | "created"
        | "waiting_for_resource"
        | "preparing"
        | "pending"
        | "running"
        | "canceling"
        | "scheduled" => CheckState::Pending,
        _ => CheckState::Neutral,
    }
}

fn pipeline_checks(
    api: &Api<'_>,
    project: &str,
    mr: &Metadata,
) -> Result<(CheckState, Vec<Check>), String> {
    let Some(pipeline) = &mr.head_pipeline else {
        return Ok((CheckState::Neutral, vec![]));
    };
    let state = check_state(&pipeline.status, false);
    let project = pipeline
        .project_id
        .or(mr.target_project_id)
        .map(|id| id.to_string())
        .unwrap_or_else(|| project.to_owned());
    let base = format!("projects/{project}/pipelines/{}", pipeline.id);
    let mut checks = Vec::<Check>::new();
    for kind in ["job", "bridge"] {
        if kind == "bridge"
            && (state != CheckState::Failed || checks.iter().any(|c| c.state == CheckState::Failed))
        {
            break;
        }
        let jobs = match api.list::<Job>(&format!("{base}/{kind}s")) {
            Ok(jobs) => jobs,
            // A fork may expose the pipeline status but restrict jobs and bridges.
            Err(err) if matches!(err.as_str(), FORBIDDEN | NOT_FOUND) => break,
            Err(err) => return Err(err),
        };
        checks.extend(jobs.into_iter().map(|job| Check {
            id: format!("{kind}:{}", job.id),
            name: job.name,
            state: check_state(&job.status, job.allow_failure),
            url: job.web_url.filter(|url| parse_http_url(url).is_ok()),
        }));
    }
    if state == CheckState::Failed && !checks.iter().any(|c| c.state == CheckState::Failed) {
        checks.push(Check {
            id: format!("pipeline:{}", pipeline.id),
            name: format!("Pipeline #{}", pipeline.id),
            state,
            url: pipeline
                .web_url
                .clone()
                .filter(|url| parse_http_url(url).is_ok()),
        });
    }
    Ok((state, checks))
}

fn note_activity(
    note: &Value,
    mr_url: &str,
    count: impl FnOnce(&str) -> String,
) -> Option<Activity> {
    let id = note["id"].as_u64()?;
    let url = format!("{mr_url}#note_{id}");
    let (id, kind, message) = if note["system"] == true {
        let body = note["body"].as_str()?.trim().to_ascii_lowercase();
        let action = if body.starts_with("approved this merge request") {
            "approved"
        } else if body.starts_with("unapproved this merge request")
            || body.starts_with("removed approval")
            || body.starts_with("revoked approval")
        {
            "approval removed"
        } else if body.starts_with("reset approvals") {
            "approvals reset"
        } else {
            return None;
        };
        let actor = ["username", "name"]
            .into_iter()
            .filter_map(|key| note["author"][key].as_str().map(str::trim))
            .find(|name| !name.is_empty())
            .map(|name| format!(" by @{}", name.trim_start_matches('@')))
            .unwrap_or_default();
        let id = format!("approval-note:{id}");
        let count = count(&id);
        (
            id,
            ActivityKind::Approval,
            Some(format!("Merge request {action}{actor}{count}: {url}")),
        )
    } else if !note["position"].is_null() || note["type"] == "DiffNote" {
        (format!("inline:{id}"), ActivityKind::InlineComment, None)
    } else {
        (format!("comment:{id}"), ActivityKind::Comment, None)
    };
    Some(Activity {
        id,
        kind,
        url,
        message,
    })
}

fn observe(
    program: &Path,
    request: MergeRequest,
    seen: Option<&HashSet<String>>,
) -> Result<ChangeRequestSnapshotData, String> {
    let mut api = Api {
        program,
        host: &request.host,
    };
    let bare = request.hostname.as_str();
    if api.host != bare && api.config("api_host", true).is_empty() {
        api.host = bare;
    }
    let (project, endpoint, mr) = match api.initial(&request) {
        Err(err)
            if api.host != bare && matches!(err.as_str(), UNAUTHORIZED | FORBIDDEN | NOT_FOUND) =>
        {
            api.host = bare;
            api.initial(&request)?
        }
        result => result?,
    };
    let url = request.url();
    if mr.iid.is_some_and(|iid| iid != request.iid)
        || mr.web_url.as_deref().is_some_and(|web| {
            !web.eq_ignore_ascii_case(&url)
                && !canonical(web).is_ok_and(|other| other.eq_ignore_ascii_case(&url))
        })
    {
        return Err("GitLab returned a different merge request.".into());
    }
    let state = match mr.state.to_ascii_lowercase().as_str() {
        "opened" | "locked" => RequestState::Open,
        "merged" => RequestState::Merged,
        _ if mr.merged_at.is_some() => RequestState::Merged,
        _ => RequestState::Closed,
    };
    let head_sha = mr
        .sha
        .as_deref()
        .filter(|sha| !sha.is_empty())
        .or_else(|| mr.diff_refs.as_ref()?["head_sha"].as_str())
        .filter(|sha| !sha.is_empty())
        .ok_or("Missing GitLab head commit SHA")?
        .to_owned();
    let (checks_state, checks) = pipeline_checks(&api, &project, &mr)?;
    let discussions = api.list::<Value>(&format!("{endpoint}/discussions"))?;
    let count = std::cell::OnceCell::new();
    let activity = discussions
        .iter()
        .filter_map(|d| d["notes"].as_array())
        .flatten()
        .filter_map(|note| {
            note_activity(note, mr.web_url.as_deref().unwrap_or(&url), |id| {
                if seen.is_none_or(|known| known.contains(id)) {
                    return String::new();
                }
                count
                    .get_or_init(|| api.approval_count(&endpoint).unwrap_or_default())
                    .clone()
            })
        })
        .collect();
    Ok(ChangeRequestSnapshotData {
        snapshot: ChangeRequestStatus {
            state,
            head_sha,
            checks_state,
            checks,
            review_decision: None,
        },
        activity,
    })
}

pub(super) async fn fetch(
    program: &Path,
    url: &str,
    seen: Option<Arc<HashSet<String>>>,
) -> Result<ChangeRequestSnapshotData, String> {
    let request = MergeRequest::parse(url)?;
    let program = program.to_owned();
    crate::services::change_requests::spawn_poll_blocking(move || {
        observe(&program, request, seen.as_deref())
    })
    .await
    .map_err(|err| err.to_string())?
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn canonicalizes_legacy_nested_projects_and_browser_tabs() {
        assert_eq!(
            canonical("http://Lab.example:8080/org/Team/Repo/merge_requests/007/diffs?tab=1")
                .unwrap(),
            "http://lab.example:8080/org/Team/Repo/-/merge_requests/7",
        );
        for url in [
            "https://user:token@lab.example/org/repo/-/merge_requests/2",
            "https://lab.example/org/re po/-/merge_requests/2",
            "http://gitlab.com/org/repo/-/merge_requests/2",
            "https://gitlab.com/org/repo/-/merge_requests/0",
            "https://gitlab.com/org/repo/-/merge_requests/2147483648",
        ] {
            assert!(canonical(url).is_err());
        }
    }

    #[test]
    fn allowed_failures_and_manual_jobs_are_neutral() {
        assert_eq!(check_state("failed", true), CheckState::Neutral);
        assert_eq!(check_state("failed", false), CheckState::Failed);
        assert_eq!(check_state("manual", true), CheckState::Neutral);
        assert_eq!(check_state("manual", false), CheckState::Pending);
        assert_eq!(check_state("running", true), CheckState::Pending);
    }

    #[test]
    fn discussion_note_identity_and_approval_message() {
        let url = "https://gitlab.com/org/repo/-/merge_requests/4";
        assert_eq!(
            note_activity(&json!({"id":1}), url, |_| String::new())
                .unwrap()
                .id,
            "comment:1"
        );
        assert_eq!(
            note_activity(&json!({"id":2,"type":"DiffNote"}), url, |_| String::new())
                .unwrap()
                .id,
            "inline:2"
        );
        assert!(
            note_activity(&json!({"id":3,"system":true,"body":"pushed"}), url, |_| {
                String::new()
            })
            .is_none()
        );
        let approval = note_activity(&json!({
            "id":4, "system":true, "body":"approved this merge request", "author":{"username":"sam"}
        }), url, |_| String::new()).unwrap();
        assert_eq!(approval.id, "approval-note:4");
        assert_eq!(approval.kind, ActivityKind::Approval);
        assert_eq!(
            approval.message,
            Some(format!("Merge request approved by @sam: {url}#note_4"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn only_unseen_approvals_fetch_counts() {
        let dir = tempfile::tempdir().unwrap();
        let cli = super::super::fake_cli(
            dir.path(),
            r#"
for endpoint in "$@"; do :; done
case "${endpoint%%\?*}" in
    */merge_requests/7) echo '{"state":"opened","sha":"abc"}' ;;
    */discussions) echo '[{"notes":[{"id":3,"system":true,"body":"approved this merge request","author":{"username":"sam"}}]}]' ;;
    projects/group%2Fproj/merge_requests/7/approvals)
        echo called >> "$0.calls"
        echo '{"approvals_required":3,"approvals_left":1}' ;;
    *) exit 1 ;;
esac
"#,
        );
        let url = "https://gitlab.com/group/proj/-/merge_requests/7";
        let read = |seen| observe(&cli, MergeRequest::parse(url).unwrap(), Some(&seen)).unwrap();
        let first = read(HashSet::new());
        assert_eq!(
            first.activity[0].message,
            Some(format!(
                "Merge request approved by @sam (2/3 approvals): {url}#note_3"
            ))
        );
        read(HashSet::from(["approval-note:3".to_owned()]));
        assert_eq!(
            std::fs::read_to_string(cli.with_extension("calls")).unwrap(),
            "called\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn subfolder_is_removed_only_from_api_project() {
        let dir = tempfile::tempdir().unwrap();
        let cli = super::super::fake_cli(
            dir.path(),
            r#"
if [ "$*" = "config get subfolder --host host" ]; then
    echo /gitlab
    exit 0
fi
for endpoint in "$@"; do :; done
case "${endpoint%%\?*}" in
    projects/group%2Fproj/merge_requests/7) echo '{"state":"opened","sha":"abc","web_url":"https://host/gitlab/group/proj/-/merge_requests/7"}' ;;
    projects/group%2Fproj/merge_requests/7/discussions) echo '[{"notes":[{"id":1}]}]' ;;
    *) exit 1 ;;
esac
"#,
        );
        let url = "https://host/gitlab/group/proj/-/merge_requests/7";
        let data = observe(&cli, MergeRequest::parse(url).unwrap(), None).unwrap();
        assert_eq!(data.activity[0].url, format!("{url}#note_1"));
    }
}
