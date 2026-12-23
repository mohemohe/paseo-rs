//! Gitea, Forgejo and Codeberg share tea credentials and REST shapes.
mod timeline;

use super::{
    checkout_target::{local_branch, repository},
    forge::{ForgeAuthState, ForgeSnapshot, compute_checks_status},
    snapshot::GitFacts,
};
use crate::services::{
    process::{CommandOutput, run_bounded},
    workspace::remote::{normalize_host, parse_git_remote_location},
};
use paseo_core::http_url::parse_http_url;
use paseo_core::workspace_provisioning::{ChangeRequestCheckoutTarget, CheckoutRef};
use paseo_protocol::{
    CheckDetails, CheckOutput, CheckoutForgeGetCheckDetailsRequest, PullRequestCheck,
    PullRequestCheckStatus as Check, PullRequestMergeable as Mergeable, PullRequestState,
    WorkspacePullRequest,
    json::{JsonObject, OptionalNullable},
};
use serde::{Deserialize, de::DeserializeOwned};
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use std::sync::{LazyLock, Mutex};
use std::time::{Instant, SystemTime, UNIX_EPOCH};
use std::{fmt::Write, io, path::Path, time::Duration};

pub(crate) struct Tea<'a> {
    pub(crate) program: &'a Path,
    pub(crate) cwd: &'a Path,
}

static STATUS_PAUSES: LazyLock<Mutex<HashMap<String, OriginPause>>> = LazyLock::new(Mutex::default);

struct HttpError {
    status: Option<u16>,
    rate_limited: bool,
    retry_after: Option<u64>,
}

fn http_status(output: &CommandOutput) -> Option<u16> {
    output
        .stderr
        .lines()
        .chain(output.stdout.lines())
        .filter_map(|line| {
            line.trim_start()
                .strip_prefix("HTTP/")?
                .split_whitespace()
                .nth(1)?
                .parse()
                .ok()
        })
        .next_back()
}

fn retry_delay(value: &str, now: u64) -> Option<u64> {
    use paseo_core::home::time::{Date, OffsetDateTime, PrimitiveDateTime, format_description};
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(seconds);
    }
    let parse = |input: &str, pattern: &str| {
        let format = format_description::parse_borrowed::<2>(pattern).ok()?;
        PrimitiveDateTime::parse(input, &format).ok()
    };
    let date = parse(
        value,
        "[weekday repr:short], [day] [month repr:short] [year] [hour]:[minute]:[second] GMT",
    )
    .or_else(|| {
        parse(
            value,
            "[weekday repr:short] [month repr:short] [day padding:space] [hour]:[minute]:[second] [year]",
        )
    })
    .or_else(|| {
        let (prefix, rest) = value.rsplit_once('-')?;
        let (year, clock) = rest.split_once(' ')?;
        if year.len() != 2 || !year.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        let two_digit: i32 = year.parse().ok()?;
        let now_date = i64::try_from(now)
            .ok()
            .and_then(|seconds| OffsetDateTime::from_unix_timestamp(seconds).ok())
            .unwrap_or(OffsetDateTime::UNIX_EPOCH);
        let century = now_date.year().div_euclid(100) * 100;
        // RFC 9110 5.6.7: pick the latest candidate (century - 100, century,
        // century + 100 + yy) not more than 50 years after now, compared by instant.
        let cutoff_date = Date::from_calendar_date(
            now_date.year() + 50,
            now_date.month(),
            now_date.day(),
        )
        .or_else(|_| Date::from_calendar_date(now_date.year() + 50, now_date.month(), 28))
        .ok()?;
        let cutoff = PrimitiveDateTime::new(cutoff_date, now_date.time())
            .assume_utc()
            .unix_timestamp();
        let pattern =
            "[weekday repr:long], [day]-[month repr:short]-[year] [hour]:[minute]:[second] GMT";
        [century - 100, century, century + 100]
            .into_iter()
            .filter_map(|base| {
                let candidate = base + two_digit;
                let date = parse(&format!("{prefix}-{candidate:04} {clock}"), pattern)?;
                (date.assume_utc().unix_timestamp() <= cutoff).then_some(date)
            })
            .max_by_key(|date| date.assume_utc().unix_timestamp())
    })?;
    Some((date.assume_utc().unix_timestamp().max(0) as u64).saturating_sub(now))
}

fn http_error(output: &CommandOutput) -> Option<HttpError> {
    let status = http_status(output);
    let rate_limited = status == Some(429)
        || (!output.success
            && output
                .stderr
                .to_ascii_lowercase()
                .contains("too many requests"));
    if !rate_limited && status.is_none_or(|code| (200..300).contains(&code)) {
        return None;
    }
    let header = |name: &str| {
        output
            .stderr
            .lines()
            .chain(output.stdout.lines())
            .find_map(|line| {
                let (key, value) = line.split_once(':')?;
                key.trim().eq_ignore_ascii_case(name).then(|| value.trim())
            })
    };
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    let retry_after = header("retry-after")
        .and_then(|v| retry_delay(v, now))
        .or_else(|| {
            let reset = header("ratelimit-reset")
                .or_else(|| header("x-ratelimit-reset"))?
                .parse::<u64>()
                .ok()?;
            (reset > 0).then(|| reset.saturating_sub(now))
        });
    Some(HttpError {
        status,
        rate_limited,
        retry_after,
    })
}

#[derive(Default)]
struct OriginPause {
    until: Option<Instant>,
    in_flight: usize,
    probing: bool,
}

impl OriginPause {
    fn deferred_until(&self) -> Option<Instant> {
        let until = self.until?;
        let now = Instant::now();
        if until > now {
            Some(until)
        } else {
            // Wait for older reads or the single recovery probe to drain.
            (self.in_flight != 0).then(|| now + Duration::from_millis(250))
        }
    }
}

// Reserve a whole poll, including all of its individual tea requests.
#[derive(Debug)]
enum StatusLoginError {
    Auth(ForgeAuthState),
    Paused(String),
}

pub(super) struct StatusPoll {
    origin: String,
    probe: bool,
    succeeded: bool,
}

impl StatusPoll {
    pub(super) fn begin(base: &str) -> Result<Self, String> {
        let origin = installation_base(base).ok_or("Invalid Gitea origin")?;
        let mut pauses = STATUS_PAUSES.lock().expect("Gitea status pauses");
        let pause = pauses.entry(origin.clone()).or_default();
        if pause.deferred_until().is_some() {
            return Err(format!("Gitea rate limit reached for {origin}."));
        }
        let probe = pause.until.is_some();
        pause.probing = probe;
        pause.in_flight += 1;
        Ok(Self {
            origin,
            probe,
            succeeded: false,
        })
    }

    pub(super) fn deferred_until(url: &str) -> Option<Instant> {
        STATUS_PAUSES
            .lock()
            .expect("Gitea status pauses")
            .get(&installation_base(url)?)?
            .deferred_until()
    }

    pub(super) fn success(mut self) {
        self.succeeded = true;
    }
}

impl Drop for StatusPoll {
    fn drop(&mut self) {
        let mut pauses = STATUS_PAUSES.lock().expect("Gitea status pauses");
        let pause = pauses.get_mut(&self.origin).expect("reserved Gitea poll");
        pause.in_flight -= 1;
        if self.probe && pause.probing {
            pause.probing = false;
            if self.succeeded {
                pause.until = None;
            }
        }
        if pause.in_flight == 0 && pause.until.is_none() {
            pauses.remove(&self.origin);
        }
    }
}

fn assert_status_origin_available(origin: &str) -> Result<(), String> {
    let pauses = STATUS_PAUSES.lock().expect("Gitea status pauses");
    if pauses
        .get(origin)
        .is_some_and(|pause| pause.until.is_some() && !pause.probing)
    {
        return Err(format!("Gitea rate limit reached for {origin}."));
    }
    Ok(())
}

fn pause_status_origin(origin: &str, retry_after: Option<u64>) {
    let until = Instant::now() + Duration::from_secs(retry_after.unwrap_or(60).clamp(1, 900));
    let mut pauses = STATUS_PAUSES.lock().expect("Gitea status pauses");
    let pause = pauses.entry(origin.to_owned()).or_default();
    pause.until = pause.until.max(Some(until));
    // A new 429 invalidates even a running probe.
    pause.probing = false;
}

// Only background status reads share pauses. Explicit CLI operations stay independent.
pub(super) struct TeaRead<'a> {
    tea: &'a Tea<'a>,
    status_origin: Option<&'a str>,
}

fn normalized(host: &str) -> String {
    let host = normalize_host(host);
    let host = host
        .strip_prefix('[')
        .and_then(|s| s.split_once(']'))
        .map_or(host.as_str(), |p| p.0);
    host.parse::<std::net::Ipv6Addr>()
        .map(|ip| ip.to_string())
        .unwrap_or_else(|_| host.into())
}

impl Tea<'_> {
    fn run(&self, args: &[&str]) -> io::Result<CommandOutput> {
        run_bounded(
            self.program,
            args,
            self.cwd,
            &[("GIT_TERMINAL_PROMPT", "0")],
            None,
            Duration::from_secs(30),
        )
    }

    fn login(&self, host: &str, base: Option<&str>) -> Result<String, ForgeAuthState> {
        self.login_with_origin(host, base).map(|(name, _)| name)
    }

    pub(crate) fn login_for_origin(&self, host: &str) -> Option<(String, String)> {
        let remote =
            super::snapshot::GitCli::new(self.cwd).stdout(&["remote", "get-url", "origin"]);
        let remote = remote.as_deref()?;
        let project = super::forge::gitea_repo(remote)?;
        self.login_with_remote_write(host, Some(remote))
            .ok()
            .map(|(name, _)| (name, project))
    }

    fn login_with_origin(
        &self,
        host: &str,
        preferred_origin: Option<&str>,
    ) -> Result<(String, Option<String>), ForgeAuthState> {
        self.login_with(host, preferred_origin, None)
    }

    fn login_with_remote(
        &self,
        host: &str,
        remote: Option<&str>,
    ) -> Result<(String, Option<String>), ForgeAuthState> {
        let base = remote.and_then(remote_base);
        let project = remote.and_then(super::forge::gitea_repo);
        self.login_with(host, base.as_deref(), project.as_deref())
    }

    // Background status polls must not probe a paused installation. Explicit
    // operations keep using `login_with_remote` without pause checks.
    fn login_with_remote_status(
        &self,
        host: &str,
        remote: Option<&str>,
    ) -> Result<(String, Option<String>), StatusLoginError> {
        let base = remote.and_then(remote_base);
        let project = remote.and_then(super::forge::gitea_repo);
        self.login_with_selection_paused(host, base.as_deref(), project.as_deref(), false, true)
    }

    // PR writes only pin a login when the installation is unambiguous, matching
    // upstream's reliance on tea's inference otherwise.
    fn login_with_remote_write(
        &self,
        host: &str,
        remote: Option<&str>,
    ) -> Result<(String, Option<String>), ForgeAuthState> {
        let base = remote.and_then(remote_base);
        let project = remote.and_then(super::forge::gitea_repo);
        self.login_with_selection(host, base.as_deref(), project.as_deref(), true)
    }

    fn login_with(
        &self,
        host: &str,
        preferred_origin: Option<&str>,
        project: Option<&str>,
    ) -> Result<(String, Option<String>), ForgeAuthState> {
        self.login_with_selection(host, preferred_origin, project, false)
    }

    fn login_with_selection(
        &self,
        host: &str,
        preferred_origin: Option<&str>,
        project: Option<&str>,
        write: bool,
    ) -> Result<(String, Option<String>), ForgeAuthState> {
        self.login_with_selection_paused(host, preferred_origin, project, write, false)
            .map_err(|error| match error {
                StatusLoginError::Auth(state) => state,
                StatusLoginError::Paused(_) => ForgeAuthState::Unauthenticated,
            })
    }

    fn login_with_selection_paused(
        &self,
        host: &str,
        preferred_origin: Option<&str>,
        project: Option<&str>,
        write: bool,
        pause_aware: bool,
    ) -> Result<(String, Option<String>), StatusLoginError> {
        use ForgeAuthState::{CliMissing, Unauthenticated};
        let out = self
            .run(&["login", "list", "-o", "json"])
            .map_err(|err| match err.kind() {
                io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied => {
                    StatusLoginError::Auth(CliMissing)
                }
                _ => StatusLoginError::Auth(Unauthenticated),
            })?;
        if !out.success {
            return Err(StatusLoginError::Auth(Unauthenticated));
        }
        let logins: Vec<Value> = serde_json::from_str(&out.stdout)
            .map_err(|_| StatusLoginError::Auth(Unauthenticated))?;
        if pause_aware && preferred_origin.is_none() {
            // SSH login discovery probes each candidate installation. Skip the
            // whole discovery while any candidate origin is paused.
            let host = normalized(host);
            let paused = logins.iter().find_map(|login| {
                let name = login["name"].as_str().filter(|s| !s.is_empty())?;
                let origin = login["url"].as_str().and_then(installation_base)?;
                let url_host = login["url"]
                    .as_str()
                    .and_then(|url| parse_git_remote_location(&format!("{url}/repo")))
                    .map(|url| url.host);
                let matches = [Some(name), login["ssh_host"].as_str(), url_host.as_deref()]
                    .into_iter()
                    .flatten()
                    .any(|s| normalized(s) == host);
                (matches && StatusPoll::deferred_until(&origin).is_some()).then_some(origin)
            });
            if let Some(origin) = paused {
                return Err(StatusLoginError::Paused(format!(
                    "Gitea rate limit reached for {origin}."
                )));
            }
        }
        let probe =
            |name: &str, project: &str, origin: Option<&str>| -> Result<bool, StatusLoginError> {
                if pause_aware
                    && let Some(origin) = origin
                    && StatusPoll::deferred_until(origin).is_some()
                {
                    return Err(StatusLoginError::Paused(format!(
                        "Gitea rate limit reached for {origin}."
                    )));
                }
                Ok(self.probe_repo(name, project))
            };
        let selected = if write {
            Self::select_login_for_write_with(logins, host, preferred_origin, project, probe)?
        } else {
            Self::select_login_with_paused(logins, host, preferred_origin, project, probe)?
        };
        selected.ok_or(StatusLoginError::Auth(Unauthenticated))
    }

    fn probe_repo(&self, login: &str, project: &str) -> bool {
        let Some((owner, repo)) = project.split_once('/') else {
            return false;
        };
        let path = repo_path(owner, repo);
        self.run(&["api", "--login", login, "-i", &path])
            .ok()
            .is_some_and(|out| out.success && matches!(http_status(&out), Some(200..=299)))
    }

    #[cfg(test)]
    fn select_login(
        logins: Vec<Value>,
        host: &str,
        preferred_origin: Option<&str>,
    ) -> Option<(String, Option<String>)> {
        Self::select_login_with(logins, host, preferred_origin, None, |_, _| false)
    }

    #[cfg(test)]
    fn select_login_with(
        logins: Vec<Value>,
        host: &str,
        preferred_origin: Option<&str>,
        project: Option<&str>,
        probe: impl Fn(&str, &str) -> bool,
    ) -> Option<(String, Option<String>)> {
        Self::select_login_probed(
            logins,
            host,
            preferred_origin,
            project,
            false,
            |name, project, _| Ok(probe(name, project)),
        )
        .ok()
        .flatten()
    }

    fn select_login_with_paused(
        logins: Vec<Value>,
        host: &str,
        preferred_origin: Option<&str>,
        project: Option<&str>,
        probe: impl Fn(&str, &str, Option<&str>) -> Result<bool, StatusLoginError>,
    ) -> Result<Option<(String, Option<String>)>, StatusLoginError> {
        Self::select_login_probed(logins, host, preferred_origin, project, false, probe)
    }

    fn select_login_probed(
        logins: Vec<Value>,
        host: &str,
        preferred_origin: Option<&str>,
        project: Option<&str>,
        write: bool,
        probe: impl Fn(&str, &str, Option<&str>) -> Result<bool, StatusLoginError>,
    ) -> Result<Option<(String, Option<String>)>, StatusLoginError> {
        if write && preferred_origin.is_some() {
            let mut matched = logins.into_iter().filter_map(|login| {
                let name = login["name"].as_str().filter(|s| !s.is_empty())?;
                let origin = login["url"].as_str().and_then(installation_base);
                (origin.as_deref() == preferred_origin).then(|| (name.into(), origin))
            });
            let selected = matched.next();
            return Ok(selected.filter(|_| matched.next().is_none()));
        }
        let host = normalized(host);
        let mut candidates = Vec::new();
        for login in logins {
            let Some(name) = login["name"].as_str().filter(|s| !s.is_empty()) else {
                continue;
            };
            let origin = login["url"].as_str().and_then(installation_base);
            if origin.is_some() && origin.as_deref() == preferred_origin {
                return Ok(Some((name.into(), origin)));
            }
            let url = login["url"]
                .as_str()
                .and_then(|url| parse_git_remote_location(&format!("{url}/repo")));
            if [
                Some(name),
                login["ssh_host"].as_str(),
                url.as_ref().map(|v| v.host.as_str()),
            ]
            .into_iter()
            .flatten()
            .any(|s| normalized(s) == host)
            {
                candidates.push((name.into(), origin));
            }
        }
        if candidates.is_empty() {
            return Ok(None);
        }
        // Reads keep the unique host candidate without probing. Writes always probe
        // SSH candidates so a stale `--login` cannot override tea's inference.
        if !write && candidates.len() == 1 {
            return Ok(candidates.pop());
        }
        if preferred_origin.is_some() {
            return Ok(None);
        }
        // Without an HTTP base (SSH remotes), probe the repository on each
        // candidate and accept the login only when exactly one succeeds.
        let Some(project) = project else {
            return Ok(None);
        };
        let mut selected = None;
        for (name, origin) in candidates {
            if probe(&name, project, origin.as_deref())? {
                if selected.is_some() {
                    return Ok(None);
                }
                selected = Some((name, origin));
            }
        }
        Ok(selected)
    }

    // For PR writes, an HTTPS remote may only pin a login whose installation base
    // matches exactly and uniquely; otherwise tea's inference is left in charge.
    // SSH remotes probe every candidate, even a single one, and pin only a
    // unique successful login.
    fn select_login_for_write_with(
        logins: Vec<Value>,
        host: &str,
        preferred_origin: Option<&str>,
        project: Option<&str>,
        probe: impl Fn(&str, &str, Option<&str>) -> Result<bool, StatusLoginError>,
    ) -> Result<Option<(String, Option<String>)>, StatusLoginError> {
        Self::select_login_probed(logins, host, preferred_origin, project, true, probe)
    }

    pub(crate) fn json<T: DeserializeOwned>(&self, args: &[&str]) -> Result<T, String> {
        TeaRead {
            tea: self,
            status_origin: None,
        }
        .json(args)
    }

    pub(super) fn status_read<'b>(&'b self, poll: &'b StatusPoll) -> TeaRead<'b> {
        TeaRead {
            tea: self,
            status_origin: Some(&poll.origin),
        }
    }
}

impl TeaRead<'_> {
    fn json<T: DeserializeOwned>(&self, args: &[&str]) -> Result<T, String> {
        if let Some(origin) = self.status_origin {
            assert_status_origin_available(origin)?;
        }
        let out = self
            .tea
            .run(args)
            .map_err(|e| format!("tea {} failed: {e}", args[0]))?;
        // tea can exit successfully on HTTP errors and write headers to either stream.
        if let Some(error) = http_error(&out) {
            if let Some(origin) = self.status_origin.filter(|_| error.rate_limited) {
                pause_status_origin(origin, error.retry_after);
            }
            if error.rate_limited {
                return Err("Gitea API returned HTTP 429".into());
            }
            if let Some(code) = error.status {
                return Err(format!("Gitea API returned HTTP {code}"));
            }
        }
        if !out.success {
            return Err(format!("tea {} failed", args[0]));
        }
        let mut body = out.stdout.trim_start();
        while body.starts_with("HTTP/") {
            body = body
                .split_once("\r\n\r\n")
                .or_else(|| body.split_once("\n\n"))
                .ok_or("Invalid tea HTTP response")?
                .1
                .trim_start();
        }
        serde_json::from_str(body).map_err(|e| format!("Invalid tea response: {e}"))
    }

    pub(crate) fn api<T: DeserializeOwned>(&self, login: &str, path: &str) -> Result<T, String> {
        self.json(&["api", "--login", login, "-i", path])
    }

    fn view(&self, number: u64, login: Option<&str>) -> Result<Value, String> {
        let id = number.to_string();
        let mut args = vec!["pr", &id, "-o", "json"];
        if let Some(login) = login {
            args.extend(["--login", login]);
        }
        let view: Value = self.json(&args)?;
        if view["index"] != number {
            return Err("Invalid Gitea PR number".into());
        }
        Ok(view)
    }
}

pub(super) fn probe(program: &Path, cwd: &Path, host: &str, remote: &str) -> Option<&'static str> {
    let tea = Tea { program, cwd };
    let (login, _) = tea.login_with_remote(host, Some(remote)).ok()?;
    Some(probe_brand(&tea, &login))
}

pub(crate) fn probe_brand(tea: &Tea<'_>, login: &str) -> &'static str {
    let status = tea
        .run(&["api", "--login", login, "-i", "/api/forgejo/v1/version"])
        .ok()
        .and_then(|out| http_status(&out));
    if matches!(status, Some(200..=299)) {
        "forgejo"
    } else {
        "gitea"
    }
}

pub(crate) fn encode(value: &str) -> String {
    let mut result = String::new();
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            result.push(char::from(b));
        } else {
            write!(result, "%{b:02X}").unwrap();
        }
    }
    result
}

pub(crate) fn repo_path(owner: &str, repo: &str) -> String {
    format!("repos/{}/{}", encode(owner), encode(repo))
}

fn identity(url: &str) -> Option<(String, String)> {
    let location = parse_git_remote_location(url)?;
    let (project, _) = location.path.rsplit_once("/pulls/")?;
    let (owner, repo) = project.rsplit_once('/')?;
    Some((owner.rsplit('/').next()?.into(), repo.into()))
}

#[derive(Deserialize)]
struct Pull {
    number: u64,
    html_url: String,
    title: String,
    state: String,
    merged: Option<bool>,
    draft: Option<bool>,
    mergeable: Option<bool>,
    head: Value,
    base: Value,
}

impl Pull {
    fn merged(&self) -> bool {
        self.merged == Some(true) || self.state == "merged"
    }

    fn open(&self) -> bool {
        !self.merged() && self.state == "open"
    }

    fn matches(&self, branch: &str, owner: &str) -> bool {
        self.head["ref"] == branch
            && self.head["repo"]["owner"]["login"]
                .as_str()
                .or_else(|| self.html_url.split("/pulls/").next()?.rsplit('/').nth(1))
                == Some(owner)
    }
}

impl TeaRead<'_> {
    fn current(
        &self,
        login: &str,
        path: &str,
        owner: &str,
        facts: &GitFacts,
        default: Option<&str>,
    ) -> Result<Option<Pull>, String> {
        let Some(target) = &facts.pull_request_target else {
            return Ok(None);
        };
        let branch = target.head_ref.as_str();
        for page in 1..=4 {
            let pulls: Vec<Pull> = self.api(
                login,
                &format!("{path}/pulls?state=open&limit=50&page={page}"),
            )?;
            let short = pulls.len() < 50;
            if let Some(pr) = pulls
                .into_iter()
                .find(|p| p.open() && p.matches(branch, owner))
            {
                return Ok(Some(pr));
            }
            if short {
                break;
            }
        }
        let pulls: Vec<Pull> = self.api(
            login,
            &format!("{path}/pulls?state=all&sort=recentupdate&page=1&limit=50"),
        )?;
        let same_sha = |p: &Pull| {
            facts
                .head_sha
                .as_ref()
                .is_some_and(|sha| p.head["sha"] == *sha)
        };
        Ok(pulls
            .into_iter()
            .filter(|p| p.matches(branch, owner) || same_sha(p))
            .min_by_key(|p| {
                if p.open() {
                    0
                } else if same_sha(p) {
                    1
                } else {
                    2
                }
            })
            .filter(|p| {
                p.open() || default != Some(facts.current_branch.as_deref().unwrap_or(branch))
            }))
    }
}

struct ActionLink {
    origin: Option<String>,
    run: u64,
    job: bool,
}

fn action_link(value: &Value) -> Option<ActionLink> {
    let raw = value.as_str()?;
    let base = parse_http_url("https://relative.invalid/").ok()?;
    let url = base.join(raw).ok()?;
    let origin = (url.origin() != base.origin()).then(|| url.origin().ascii_serialization());
    let (_, suffix) = url.path().rsplit_once("/actions/runs/")?;
    let suffix = suffix.strip_suffix('/').unwrap_or(suffix);
    let (run, job) = match suffix.split_once("/jobs/") {
        Some((run, job)) if !job.is_empty() && job.bytes().all(|b| b.is_ascii_digit()) => {
            (run, true)
        }
        Some(_) => return None,
        None => (suffix, false),
    };
    if !run.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(ActionLink {
        origin,
        run: run.parse().ok()?,
        job,
    })
}

// Select executions across all pages before deduplicating task IDs. The API
// exposes no attempt number, so siblings in the winning execution all count.
pub(super) fn check_sources<'a>(
    statuses: &'a [Value],
    tasks: &'a [Value],
    sha: &str,
) -> Vec<(&'a Value, bool)> {
    let mut latest = HashMap::new();
    let mut candidates = Vec::new();
    for task in tasks {
        let Some(id) = task["id"].as_u64() else {
            continue;
        };
        if task["head_sha"] != sha || !task["status"].is_string() {
            continue;
        }
        let field = |key: &str| task[key].as_str().filter(|s| !s.is_empty());
        let link = action_link(&task["url"]);
        let number = task["run_number"].as_u64();
        let execution = if let Some(n) = number {
            format!("number:{n}")
        } else if let Some(link) = &link {
            format!("run:{}", link.run)
        } else if let Some(url) = field("url") {
            format!("url:{url}")
        } else {
            format!("task:{id}")
        };
        let workflow = if let Some(key) = field("workflow_id") {
            format!("workflow:{key}")
        } else if let Some(name) = field("name").or_else(|| field("display_title")) {
            format!("name:{name}")
        } else {
            execution.clone()
        };
        let time = task["created_at"]
            .as_str()
            .or_else(|| task["run_started_at"].as_str())
            .and_then(crate::services::workspace::iso8601_to_unix_ms)
            .unwrap_or_default();
        let rank = (number.unwrap_or_default(), time, id);
        let best = latest
            .entry(workflow.clone())
            .or_insert((rank, execution.clone()));
        if rank > best.0 {
            *best = (rank, execution.clone());
        }
        candidates.push((task, id, workflow, execution, link));
    }

    // Browser URLs embed the run ID, unrelated to the repository run_number.
    let mut runs = HashSet::new();
    let mut origins = HashSet::new();
    let mut seen = HashSet::new();
    let mut actions = Vec::new();
    for (task, id, workflow, execution, link) in candidates {
        if latest[&workflow].1 != execution {
            continue;
        }
        if let Some(link) = link {
            runs.insert(link.run);
            origins.extend(link.origin);
        }
        if seen.insert(id) {
            actions.push((task, true));
        }
    }
    statuses
        .iter()
        .filter(|status| {
            !action_link(&status["target_url"]).is_some_and(|link| {
                link.job
                    && runs.contains(&link.run)
                    && link.origin.is_none_or(|origin| origins.contains(&origin))
            })
        })
        .map(|status| (status, false))
        .chain(actions)
        .collect()
}

fn details(item: &Value, task: bool) -> Result<CheckDetails, String> {
    let check = check(item, task).ok_or("Invalid Gitea check")?;
    let field = |key: &str| item[key].as_str().map(str::to_owned);
    let output = if task {
        Some(CheckOutput {
            title: super::nullable(
                field("display_title")
                    .or_else(|| field("name"))
                    .or_else(|| field("workflow_id")),
            ),
            summary: super::nullable(field("workflow_id")),
            text: OptionalNullable::Null,
        })
    } else {
        field("description").map(|summary| CheckOutput {
            title: super::nullable(field("context").filter(|s| !s.is_empty())),
            summary: OptionalNullable::Value(summary),
            text: OptionalNullable::Null,
        })
    };
    Ok(CheckDetails {
        check_run_id: check
            .check_run_id
            .or(check.workflow_run_id)
            .ok_or("Missing check ID")?,
        workflow_run_id: check
            .workflow_run_id
            .map_or(OptionalNullable::Missing, OptionalNullable::Value),
        name: check.name,
        status: super::nullable(field("status")),
        conclusion: OptionalNullable::Value(check.status.as_str().to_owned()),
        url: super::nullable(check.url.0),
        details_url: super::nullable(field("url")),
        output: super::nullable(output),
        ..Default::default()
    })
}

fn check(item: &Value, task: bool) -> Option<PullRequestCheck> {
    let id = item["id"].as_u64()?;
    let raw = item["status"].as_str()?.to_ascii_lowercase();
    let status = match raw.as_str() {
        "success" => Check::Success,
        "failure" | "error" | "warning" | "failed" => Check::Failure,
        "skipped" => Check::Skipped,
        "cancelled" | "canceled" if task => Check::Cancelled,
        _ => Check::Pending,
    };
    let traits = match raw.as_str() {
        "warning" if !task => Some(vec!["warning".into()]),
        "blocked" if task && item["need_approval"] == true => Some(vec!["action_required".into()]),
        _ => None,
    };
    let name = if task {
        ["name", "display_title", "workflow_id"]
            .iter()
            .find_map(|key| item[*key].as_str().filter(|s| !s.is_empty()))
            .map(str::to_owned)
            .unwrap_or_else(|| format!("actions-{id}"))
    } else {
        item["context"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .unwrap_or_else(|| format!("status-{id}"))
    };
    Some(PullRequestCheck {
        name,
        status,
        traits,
        url: item[if task { "url" } else { "target_url" }]
            .as_str()
            .map(str::to_owned)
            .into(),
        check_run_id: (!task).then_some(id),
        workflow_run_id: task.then_some(id),
        workflow: None,
        duration: None,
        extra: JsonObject::new(),
    })
}

fn approval_checks(
    sources: Vec<(&Value, bool)>,
    sha: &str,
    load_runs: impl FnOnce() -> Option<Vec<Value>>,
) -> Vec<PullRequestCheck> {
    let task_ids: HashSet<_> = sources
        .iter()
        .filter(|(_, task)| *task)
        .filter_map(|(item, _)| action_link(&item["url"]).map(|link| link.run))
        .collect();
    let blocked = |item: &Value| {
        item["status"]
            .as_str()
            .is_some_and(|s| s.eq_ignore_ascii_case("blocked"))
    };
    let needs_runs = sources.iter().any(|(item, task)| {
        if *task {
            blocked(item)
        } else {
            action_link(&item["target_url"]).is_some_and(|link| !task_ids.contains(&link.run))
                && check(item, false).is_some_and(|c| c.status == Check::Pending)
        }
    });

    // Shadow statuses link to global run IDs. Blocked tasks use repo-local numbers
    // and require explicit approval, even on forks.
    let mut ids = HashSet::new();
    let mut numbers = HashSet::new();
    if needs_runs && let Some(runs) = load_runs() {
        for run in runs {
            if run
                .get("head_sha")
                .or_else(|| run.get("commit_sha"))
                .and_then(Value::as_str)
                != Some(sha)
            {
                continue;
            }
            let explicit = run["need_approval"] == true;
            if explicit
                && let Some(number) = run
                    .get("run_number")
                    .or_else(|| run.get("index_in_repo"))
                    .and_then(Value::as_u64)
            {
                numbers.insert(number);
            }
            let pr = &run["pull_requests"][0];
            let fork = matches!((pr["head"]["repo"]["id"].as_u64(), pr["base"]["repo"]["id"].as_u64()),
                (Some(head), Some(base)) if head != base);
            let held = run["status"].as_str().is_some_and(|s| {
                s.eq_ignore_ascii_case("waiting") || s.eq_ignore_ascii_case("blocked")
            });
            if (explicit || (held && fork))
                && let Some(id) = run["id"].as_u64()
            {
                ids.insert(id);
            }
        }
    }
    sources
        .into_iter()
        .filter_map(|(item, task)| {
            let mut result = check(item, task)?;
            let required = if task {
                blocked(item)
                    && item["run_number"]
                        .as_u64()
                        .is_some_and(|n| numbers.contains(&n))
            } else {
                action_link(&item["target_url"]).is_some_and(|link| ids.contains(&link.run))
            };
            if required {
                result.status = Check::Pending;
                result.traits = Some(vec!["action_required".into()]);
            }
            Some(result)
        })
        .collect()
}

impl TeaRead<'_> {
    fn combined(&self, login: &str, path: &str, sha: &str) -> Value {
        self.api(login, &format!("{path}/commits/{}/status", encode(sha)))
            .unwrap_or_default()
    }

    fn tasks(&self, login: &str, path: &str, sha: &str) -> Vec<Value> {
        let mut matching = Vec::new();
        let mut fetched = 0;
        for page in 1..=5 {
            let Ok(response) =
                self.api::<Value>(login, &format!("{path}/actions/tasks?limit=50&page={page}"))
            else {
                break;
            };
            let Some(tasks) = response["workflow_runs"].as_array() else {
                break;
            };
            matching.extend(tasks.iter().filter(|t| t["head_sha"] == sha).cloned());
            fetched += tasks.len() as u64;
            if tasks.is_empty()
                || response["total_count"]
                    .as_u64()
                    .is_some_and(|n| n <= fetched)
            {
                break;
            }
        }
        matching
    }
}

impl Tea<'_> {
    pub(super) fn check_details(
        &self,
        host: &str,
        home: &Path,
        request: &CheckoutForgeGetCheckDetailsRequest,
    ) -> Result<CheckDetails, String> {
        let (Some(owner), Some(repo)) = (&request.repo_owner, &request.repo_name) else {
            return Err("Gitea getCheckDetails requires repoOwner and repoName".into());
        };
        let remote =
            super::snapshot::GitCli::new(self.cwd).stdout(&["remote", "get-url", "origin"]);
        let (login, _) = self
            .login_with_remote(host, remote.as_deref())
            .map_err(|_| "Gitea login unavailable")?;
        let read = TeaRead {
            tea: self,
            status_origin: None,
        };
        let path = repo_path(owner, repo);
        let number = match request.change_request_number {
            Some(number) => number,
            None => {
                let facts = super::snapshot::collect_git_facts(self.cwd, home)
                    .ok_or("Gitea check details require a current branch")?;
                let branch = facts
                    .current_branch
                    .as_deref()
                    .ok_or("Gitea check details require a current branch")?;
                let project = facts
                    .remote_url
                    .as_deref()
                    .and_then(super::forge::gitea_repo);
                let (origin_owner, origin_repo) = project
                    .as_deref()
                    .and_then(|s| s.split_once('/'))
                    .ok_or("Invalid Gitea origin")?;
                read.current(
                    &login,
                    &repo_path(origin_owner, origin_repo),
                    origin_owner,
                    &facts,
                    None,
                )?
                .ok_or_else(|| format!("Gitea pull request for branch {branch} was not found"))?
                .number
            }
        };
        let pull: Value = read.api(&login, &format!("{path}/pulls/{number}"))?;
        let sha = pull["head"]["sha"]
            .as_str()
            .filter(|s| !s.is_empty())
            .ok_or_else(|| format!("Gitea pull request #{number} did not include a head SHA"))?;
        if let Some(id) = request.check_run_id {
            let combined = read.combined(&login, &path, sha);
            if let Some(status) = combined["statuses"]
                .as_array()
                .and_then(|entries| entries.iter().find(|entry| entry["id"] == id))
            {
                return details(status, false);
            }
        }
        let id = request
            .workflow_run_id
            .or(request.check_run_id)
            .ok_or("Missing check ID")?;
        let tasks = read.tasks(&login, &path, sha);
        let task = tasks
            .iter()
            .find(|task| task["id"] == id)
            .ok_or_else(|| format!("Gitea check {id} was not found"))?;
        details(task, true)
    }

    pub(super) fn pr_write(&self, args: &[&str]) -> Result<String, String> {
        let command = format!("tea pr {}", args[1]);
        let out = self.run(args).map_err(|_| format!("{command} failed"))?;
        if !out.success {
            let code = out.code.map_or_else(|| "none".into(), |n| n.to_string());
            return Err(format!("{command} failed (exit code: {code})"));
        }
        Ok(out.stdout)
    }
}

impl TeaRead<'_> {
    fn checks(&self, login: &str, path: &str, sha: &str) -> Vec<PullRequestCheck> {
        let combined = self.combined(login, path, sha);
        let statuses = combined["statuses"]
            .as_array()
            .map(Vec::as_slice)
            .unwrap_or_default();
        let matching = self.tasks(login, path, sha);
        approval_checks(check_sources(statuses, &matching, sha), sha, || {
            let mut runs = Vec::new();
            for page in 1..=5 {
                let url = format!(
                    "{path}/actions/runs?head_sha={}&limit=50&page={page}",
                    encode(sha)
                );
                let response = self.api::<Value>(login, &url).ok()?;
                let batch = response["workflow_runs"].as_array()?;
                runs.extend_from_slice(batch);
                if batch.is_empty()
                    || response["total_count"]
                        .as_u64()
                        .is_some_and(|n| n <= runs.len() as u64)
                {
                    break;
                }
            }
            Some(runs)
        })
    }

    fn status(&self, login: &str, pr: Pull, project: (&str, &str)) -> WorkspacePullRequest {
        let (owner, repo) =
            identity(&pr.html_url).unwrap_or_else(|| (project.0.into(), project.1.into()));
        let merged = pr.merged();
        let open = pr.open();
        let title = pr.title.to_ascii_lowercase();
        let draft = open
            && pr.draft.unwrap_or_else(|| {
                pr.mergeable != Some(true)
                    && (title.starts_with("wip:") || title.starts_with("[wip]"))
            });
        let mergeable = match pr.mergeable {
            Some(true) => Mergeable::Mergeable,
            Some(false) if !draft => Mergeable::Conflicting,
            _ => Mergeable::Unknown,
        };
        let mut extra = JsonObject::new();
        extra.insert("projectPath".into(), json!(format!("{owner}/{repo}")));
        extra.insert("forgeSpecific".into(), json!({
            "forge":"gitea", "mergeable":pr.mergeable.unwrap_or(false), "hasMerged":merged, "ciStatus":null
        }));
        let sha = pr.head["sha"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let path = format!("{}/pulls/{}", repo_path(&owner, &repo), pr.number);
                Some(
                    self.api::<Value>(login, &path).ok()?["head"]["sha"]
                        .as_str()?
                        .to_owned(),
                )
            });
        let checks = if let Some(sha) = sha.filter(|s| !s.is_empty()) {
            extra.insert("headSha".into(), json!(sha));
            self.checks(login, &repo_path(&owner, &repo), &sha)
        } else {
            Vec::new()
        };
        WorkspacePullRequest {
            number: Some(pr.number),
            url: pr.html_url,
            title: pr.title,
            state: if merged {
                PullRequestState::Merged
            } else if open {
                PullRequestState::Open
            } else {
                PullRequestState::Closed
            },
            base_ref_name: pr.base["ref"].as_str().unwrap_or_default().into(),
            head_ref_name: pr.head["ref"].as_str().unwrap_or_default().into(),
            is_merged: merged,
            is_draft: Some(draft),
            mergeable: Some(mergeable),
            checks_status: Some(compute_checks_status(&checks)),
            checks: Some(checks),
            review_decision: OptionalNullable::Null,
            repo_owner: Some(owner),
            repo_name: Some(repo),
            github: OptionalNullable::Missing,
            extra,
        }
    }
}

pub(super) fn installation_base(value: &str) -> Option<String> {
    let url = parse_http_url(value).ok()?;
    Some(format!(
        "{}{}",
        url.origin().ascii_serialization(),
        url.path().trim_end_matches('/')
    ))
}

pub(super) fn remote_base(remote: &str) -> Option<String> {
    let url = parse_http_url(remote).ok()?;
    let (parent, _) = url.path().trim_end_matches('/').rsplit_once('/')?;
    let (prefix, _) = parent.rsplit_once('/')?;
    Some(format!("{}{prefix}", url.origin().ascii_serialization()))
}

pub(super) fn poll_status(
    program: &Path,
    cwd: &Path,
    host: &str,
    brand: &str,
    facts: &GitFacts,
) -> (ForgeSnapshot, Option<Option<String>>) {
    let tea = Tea { program, cwd };
    let mut snapshot = ForgeSnapshot::new(ForgeAuthState::Authenticated, Some(brand.into()));
    let remote_origin = facts.remote_url.as_deref().and_then(remote_base);
    let (login, login_origin) =
        match tea.login_with_remote_status(host, facts.remote_url.as_deref()) {
            Ok(login) => login,
            Err(StatusLoginError::Auth(auth)) => {
                return (ForgeSnapshot::new(auth, Some(brand.into())), None);
            }
            Err(StatusLoginError::Paused(error)) => {
                snapshot.error = Some(error);
                return (snapshot, None);
            }
        };
    // The selected tea endpoint also identifies the HTTP origin for SSH remotes.
    let base = login_origin
        .or(remote_origin)
        .unwrap_or_else(|| format!("https://{host}"));
    let poll = match StatusPoll::begin(&base) {
        Ok(poll) => poll,
        Err(error) => {
            snapshot.error = Some(error);
            return (snapshot, None);
        }
    };
    let tea = tea.status_read(&poll);
    let project = facts
        .remote_url
        .as_deref()
        .and_then(super::forge::gitea_repo);
    let Some((owner, repo)) = project.as_deref().and_then(|s| s.split_once('/')) else {
        return (snapshot, None);
    };
    let path = repo_path(owner, repo);
    let metadata = tea.api::<Value>(&login, &path).ok();
    let default = metadata.as_ref().and_then(|v| v["default_branch"].as_str());
    match tea.current(&login, &path, owner, facts, default) {
        Ok(pr) => snapshot.pull_request = pr.map(|p| tea.status(&login, p, (owner, repo))),
        Err(e) => snapshot.error = Some(e),
    }
    // Optional metadata and check reads normally tolerate errors, except an origin pause.
    if let Err(error) = assert_status_origin_available(&poll.origin) {
        snapshot.error = Some(error);
        snapshot.pull_request = None;
        return (snapshot, None);
    }
    if snapshot.error.is_none() {
        poll.success();
    }
    (
        snapshot,
        metadata.map(|v| v["parent"]["full_name"].as_str().map(str::to_owned)),
    )
}

fn is_ssh_remote(remote: &str) -> bool {
    let trimmed = remote.trim();
    if trimmed.contains("://") {
        trimmed
            .split_once("://")
            .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("ssh"))
    } else {
        parse_git_remote_location(trimmed).is_some()
    }
}

// A fallback to another remote's refs/pull/N/head is only safe when that
// repository's pull request N has the same head SHA as the resolved PR.
fn pull_ref_matches(
    tea: &Tea<'_>,
    read: &TeaRead<'_>,
    url: &str,
    project: &str,
    number: u64,
    pr: &Value,
) -> bool {
    let Some(expected) = pr["head"]["sha"].as_str().filter(|sha| !sha.is_empty()) else {
        return false;
    };
    let Some(location) = parse_git_remote_location(url) else {
        return false;
    };
    let base = remote_base(url);
    let Ok((login, _)) = tea.login_with(&location.host, base.as_deref(), Some(project)) else {
        return false;
    };
    let Some((owner, repo)) = project.split_once('/') else {
        return false;
    };
    let path = format!("{}/pulls/{number}", repo_path(owner, repo));
    read.api::<Value>(&login, &path)
        .ok()
        .and_then(|other| other["head"]["sha"].as_str().map(str::to_owned))
        .is_some_and(|sha| sha == expected)
}

pub(super) fn checkout_target(
    program: &Path,
    cwd: &Path,
    forge: &str,
    host: &str,
    remote: &str,
    number: u64,
    supplied: Option<&str>,
) -> Result<ChangeRequestCheckoutTarget, String> {
    let tea = Tea { program, cwd };
    let base = remote_base(remote);
    let is_https = base.is_some();
    let mut candidate_meta = Vec::new();
    let read = TeaRead {
        tea: &tea,
        status_origin: None,
    };
    let (pr, branch, base_ref, selected_remote) = if let Some(origin_base) = base {
        let origin_project = super::forge::gitea_repo(remote).ok_or("Invalid Gitea origin")?;
        let origin_host = parse_git_remote_location(remote)
            .map(|location| location.host)
            .unwrap_or_else(|| host.to_owned());
        // In a fork checkout the pull request lives in the upstream repository.
        let upstream = super::snapshot::GitCli::new(cwd)
            .stdout(&["remote", "get-url", "upstream"])
            .and_then(|url| {
                let project = super::forge::gitea_repo(&url)?;
                let remote_host = parse_git_remote_location(&url)?.host;
                let (remote_base, login) = match remote_base(&url) {
                    Some(base) => (base, None),
                    // An SSH/SCP upstream has no web base and may target a
                    // different installation on the same host, so resolve its
                    // login independently by probing the upstream repository.
                    None if is_ssh_remote(&url) => {
                        let (login, base) = tea.login_with_remote(&remote_host, Some(&url)).ok()?;
                        (base?, Some(login))
                    }
                    None => return None,
                };
                Some((url, remote_base, project, remote_host, login))
            });
        // Only prefer upstream first when the origin repository reports it as
        // the fork parent; an unrelated `upstream` remote must not win.
        let upstream_is_parent = upstream.as_ref().is_some_and(|(_, _, project, _, _)| {
            let Some((owner, repo)) = origin_project.split_once('/') else {
                return false;
            };
            tea.login(&origin_host, Some(&origin_base))
                .ok()
                .and_then(|login| read.api::<Value>(&login, &repo_path(owner, repo)).ok())
                .and_then(|metadata| metadata["parent"]["full_name"].as_str().map(str::to_owned))
                .is_some_and(|parent| parent.eq_ignore_ascii_case(project))
        });
        let origin_entry = (
            "origin",
            remote.to_owned(),
            origin_base,
            origin_project,
            origin_host,
            None,
        );
        let upstream_entry = upstream.map(|(url, remote_base, project, remote_host, login)| {
            ("upstream", url, remote_base, project, remote_host, login)
        });
        let candidates = match (upstream_is_parent, upstream_entry) {
            (true, Some(upstream)) => vec![upstream, origin_entry],
            (_, Some(upstream)) => vec![origin_entry, upstream],
            (_, None) => vec![origin_entry],
        };
        candidate_meta = candidates.clone();
        let mut resolved = None;
        let mut login_error = false;
        let mut api_error = None;
        for (name, _url, remote_base, project, remote_host, prelogin) in candidates {
            let login = match prelogin {
                Some(login) => login,
                None => match tea.login(&remote_host, Some(&remote_base)) {
                    Ok(login) => login,
                    Err(_) => {
                        login_error = true;
                        continue;
                    }
                },
            };
            let (owner, repo) = project.split_once('/').ok_or("Invalid Gitea origin")?;
            let path = format!("{}/pulls/{number}", repo_path(owner, repo));
            match read.api::<Value>(&login, &path) {
                Ok(pr) => {
                    let branch = pr["head"]["ref"].as_str().unwrap_or_default().to_owned();
                    let base_ref = pr["base"]["ref"].as_str().unwrap_or_default().to_owned();
                    resolved = Some((pr, branch, base_ref, name));
                    break;
                }
                Err(error) => api_error = Some(error),
            }
        }
        match resolved {
            Some(found) => found,
            None => {
                return Err(api_error.unwrap_or_else(|| {
                    if login_error {
                        "Gitea login unavailable".into()
                    } else {
                        "Gitea pull request lookup failed".into()
                    }
                }));
            }
        }
    } else {
        let (login, _) = tea
            .login_with_remote(host, Some(remote))
            .map_err(|_| "Gitea login unavailable")?;
        let project = super::forge::gitea_repo(remote);
        if let Some((owner, repo)) = project.as_deref().and_then(|p| p.split_once('/')) {
            // SSH has no web base. Read the PR explicitly with the login chosen by
            // the repository probe; tea would otherwise infer another installation.
            let path = format!("{}/pulls/{number}", repo_path(owner, repo));
            let pr: Value = read.api(&login, &path)?;
            let branch = pr["head"]["ref"].as_str().unwrap_or_default().to_owned();
            let base_ref = pr["base"]["ref"].as_str().unwrap_or_default().to_owned();
            (pr, branch, base_ref, "origin")
        } else {
            let view = read.view(number, Some(&login))?;
            let (owner, repo) = view["url"]
                .as_str()
                .and_then(identity)
                .ok_or("Invalid Gitea PR URL")?;
            let pr: Value = read.api(
                &login,
                &format!("{}/pulls/{number}", repo_path(&owner, &repo)),
            )?;
            let branch = view["head"].as_str().unwrap_or_default().to_owned();
            let base_ref = view["base"].as_str().unwrap_or_default().to_owned();
            (pr, branch, base_ref, "origin")
        }
    };
    let pull = format!("refs/pull/{number}/head");
    let pull_only = pr["flow"] == 1 || pr["head"]["ref"] == pull;
    let source = &pr["head"]["repo"];
    let base_id = pr["base"]["repo"]["id"]
        .as_u64()
        .ok_or("Missing Gitea base repository id")?;
    let cross = source["id"].as_u64() != Some(base_id);
    let branch = branch.rsplit(':').next().unwrap_or_default();
    let head = supplied
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(branch);
    if head.is_empty() {
        return Err("Missing Gitea PR head".into());
    }
    let head_sha = pr["head"]["sha"]
        .as_str()
        .filter(|sha| !sha.is_empty())
        .map(str::to_owned);
    let mut checkout_refs = vec![CheckoutRef {
        remote_name: Some(selected_remote.into()),
        remote_ref: pull.clone(),
        expected_sha: None,
    }];
    if !cross && !pull_only && !branch.is_empty() {
        checkout_refs.push(CheckoutRef {
            remote_name: Some(selected_remote.into()),
            remote_ref: format!("refs/heads/{branch}"),
            expected_sha: None,
        });
    }
    let fallback = if selected_remote == "upstream" {
        "origin"
    } else {
        "upstream"
    };
    let fallback_source = if is_https {
        candidate_meta
            .iter()
            .find(|(name, ..)| *name == fallback)
            .map(|(_, url, _, project, _, _)| (url.clone(), project.clone()))
    } else {
        super::snapshot::GitCli::new(cwd)
            .stdout(&["remote", "get-url", "upstream"])
            .and_then(|url| super::forge::gitea_repo(&url).map(|project| (url, project)))
    };
    // Another remote's refs/pull/N/head can point at a different PR with the same
    // number, so only fall back to it when its head commit matches the PR.
    if fallback_source
        .is_some_and(|(url, project)| pull_ref_matches(&tea, &read, &url, &project, number, &pr))
    {
        checkout_refs.push(CheckoutRef {
            remote_name: Some(fallback.into()),
            remote_ref: pull,
            expected_sha: head_sha,
        });
    }
    let login = source["owner"]["login"].as_str();
    let ssh = source["ssh_url"].as_str();
    let web = source["html_url"].as_str();
    Ok(ChangeRequestCheckoutTarget {
        forge: forge.into(),
        number,
        base_ref,
        head_ref: head.into(),
        local_branch_name: if cross {
            local_branch(head, number, login)
        } else {
            head.into()
        },
        head_repository_owner: login.filter(|_| cross).map(str::to_owned),
        head_repository: cross.then(|| repository(login, web.or(ssh))),
        is_cross_repository: cross,
        checkout_refs,
        push_remote_url: ssh.or(web).filter(|_| cross).map(str::to_owned),
        track_origin_head: !cross && !pull_only,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_installation_and_repository() {
        for (remote, base) in [
            ("https://H:443/a/b/o/r.git///", Some("https://h/a/b")),
            ("https://h:3000/o/r", Some("https://h:3000")),
            ("http://h:80/o/r.git", Some("http://h")),
            ("ssh://git@h:2222/a/o/r.git", None),
            ("git@h:o/r.git", None),
        ] {
            assert_eq!(remote_base(remote).as_deref(), base);
            assert_eq!(
                super::super::forge::gitea_repo(remote).as_deref(),
                Some("o/r")
            );
        }
    }

    #[test]
    fn exact_installation_precedes_unique_host_fallback() {
        let logins = vec![
            json!({"name":"root","url":"https://H:443/"}),
            json!({"name":"port","url":"https://h:3000/"}),
            json!({"name":"path","url":"https://h/gitea///"}),
        ];
        for (base, name) in [
            ("https://h", "root"),
            ("https://h:3000", "port"),
            ("https://h/gitea", "path"),
        ] {
            assert_eq!(
                Tea::select_login(logins.clone(), "h", Some(base))
                    .unwrap()
                    .0,
                name
            );
        }
        assert!(Tea::select_login(logins.clone(), "h", None).is_none());
        assert!(Tea::select_login(logins.clone(), "h", Some("https://h/other")).is_none());
        assert_eq!(
            Tea::select_login(vec![logins[0].clone()], "h", None)
                .unwrap()
                .0,
            "root"
        );
    }

    #[test]
    fn write_login_requires_unique_exact_https_installation() {
        let logins = vec![
            json!({"name":"personal","url":"https://h/forgejo"}),
            json!({"name":"bot","url":"https://h/forgejo"}),
        ];
        let select = |logins: Vec<Value>| {
            Tea::select_login_for_write_with(
                logins,
                "h",
                Some("https://h/forgejo"),
                Some("o/r"),
                |_, _, _| panic!("HTTPS write selection must not probe"),
            )
            .unwrap()
        };
        assert_eq!(select(logins), None);
        assert_eq!(
            select(vec![json!({"name":"personal","url":"https://h/forgejo"})]),
            Some(("personal".into(), Some("https://h/forgejo".into())))
        );
    }

    #[test]
    fn write_login_probes_unique_ssh_candidate() {
        let logins = vec![json!({"name":"g","url":"https://h/gitea","ssh_host":"h"})];
        let write = |succeeds: bool| {
            Tea::select_login_for_write_with(
                logins.clone(),
                "h",
                None,
                Some("o/r"),
                move |name, project, origin| {
                    assert_eq!(
                        (name, project, origin),
                        ("g", "o/r", Some("https://h/gitea"))
                    );
                    Ok(succeeds)
                },
            )
            .unwrap()
        };
        assert_eq!(write(false), None);
        assert_eq!(
            write(true),
            Some(("g".into(), Some("https://h/gitea".into())))
        );
        assert_eq!(
            Tea::select_login_for_write_with(logins.clone(), "h", None, None, |_, _, _| panic!(
                "probe must not run without a project"
            ),)
            .unwrap(),
            None
        );
        assert_eq!(
            Tea::select_login_with(logins, "h", None, Some("o/r"), |_, _| panic!(
                "probe must not run for a unique read candidate"
            ),),
            Some(("g".into(), Some("https://h/gitea".into())))
        );
    }

    #[test]
    fn ssh_ambiguous_login_is_resolved_by_repository_probe() {
        let logins = vec![
            json!({"name":"g","url":"https://h/gitea","ssh_host":"h"}),
            json!({"name":"f","url":"https://h/forgejo","ssh_host":"h"}),
        ];
        let select = |succeeds: &[&str]| {
            Tea::select_login_with(logins.clone(), "h", None, Some("o/r"), |name, project| {
                assert_eq!(project, "o/r");
                succeeds.contains(&name)
            })
        };
        assert_eq!(
            select(&["f"]),
            Some(("f".into(), Some("https://h/forgejo".into())))
        );
        assert_eq!(select(&["g", "f"]), None);
        assert_eq!(select(&[]), None);
        // A single host candidate keeps the existing behavior without probing.
        assert_eq!(
            Tea::select_login_with(
                vec![logins[0].clone()],
                "h",
                None,
                Some("o/r"),
                |_, _| panic!("probe must not run for a unique candidate")
            ),
            Some(("g".into(), Some("https://h/gitea".into())))
        );
        // HTTPS remotes keep exact-origin matching and never probe.
        assert_eq!(
            Tea::select_login_with(
                logins.clone(),
                "h",
                Some("https://h/other"),
                Some("o/r"),
                |_, _| panic!("probe must not run for HTTPS remotes")
            ),
            None
        );
        // SSH probing requires an owner/repository from the remote.
        assert_eq!(
            Tea::select_login_with(logins.clone(), "h", None, None, |_, _| panic!()),
            None
        );
    }

    #[test]
    #[cfg(unix)]
    fn login_for_origin_selects_login_matching_installation() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(
            dir.path().join(".git/config"),
            "[remote \"origin\"]\n\turl = https://h/forgejo/o/r.git\n",
        )
        .unwrap();
        let program = dir.path().join("tea");
        fs::write(
            &program,
            r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"g","url":"https://h/gitea"},{"name":"f","url":"https://h/forgejo"}]\n';;
  *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let tea = Tea {
            program: &program,
            cwd: dir.path(),
        };
        assert_eq!(
            tea.login_for_origin("h"),
            Some(("f".to_string(), "o/r".to_string()))
        );
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert_eq!(calls.lines().collect::<Vec<_>>(), ["login list -o json"]);
    }

    #[test]
    #[cfg(unix)]
    fn ssh_ambiguous_login_probes_repository_on_each_candidate() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("tea");
        fs::write(
            &program,
            r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"g","url":"https://h/gitea"},{"name":"f","url":"https://h/forgejo"}]\n';;
  "api --login g -i repos/o/r") printf 'HTTP/1.1 404 Not Found\r\n\r\n{}';;
  "api --login f -i repos/o/r") printf 'HTTP/1.1 200 OK\r\n\r\n{}';;
  *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let tea = Tea {
            program: &program,
            cwd: dir.path(),
        };
        let (login, origin) = tea.login_with_remote("h", Some("git@h:o/r.git")).unwrap();
        assert_eq!(login, "f");
        assert_eq!(origin.as_deref(), Some("https://h/forgejo"));
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(calls.contains("api --login g -i repos/o/r"), "{calls}");
        assert!(calls.contains("api --login f -i repos/o/r"), "{calls}");
    }

    #[test]
    #[cfg(unix)]
    fn paused_origin_skips_login_probe_during_status_poll() {
        use crate::services::git::snapshot::UpstreamStatus;
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let host = "paused-probe-498.example";
        let program = dir.path().join("tea");
        fs::write(
            &program,
            r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"g","url":"https://paused-probe-498.example/gitea","ssh_host":"paused-probe-498.example"},{"name":"f","url":"https://paused-probe-498.example/forgejo","ssh_host":"paused-probe-498.example"}]\n';;
  "api --login g -i repos/o/r") printf 'HTTP/1.1 200 OK\r\n\r\n{}';;
  "api --login f -i repos/o/r") printf 'HTTP/1.1 200 OK\r\n\r\n{}';;
  *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let paused = installation_base(&format!("https://{host}/gitea")).unwrap();
        pause_status_origin(&paused, Some(60));
        let facts = GitFacts {
            repo_root: "/repo".to_owned(),
            worktree_relative_cwd: Some(String::new()),
            main_repo_root: None,
            current_branch: Some("main".to_owned()),
            remote_url: Some(format!("git@{host}:o/r.git")),
            is_paseo_owned_worktree: false,
            is_dirty: Some(false),
            base_ref: None,
            base_ref_exact: None,
            has_stored_base_ref: false,
            comparison_base_ref: None,
            default_base_ref: None,
            base_ref_branch: None,
            ahead_behind: None,
            upstream: UpstreamStatus::None,
            pull_remote: None,
            push_remote: None,
            diff_stat: None,
            head_sha: None,
            pull_request_target: None,
            git_dirs: None,
        };
        let (snapshot, _) = poll_status(&program, dir.path(), host, "gitea", &facts);
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap_or_default();
        assert!(!calls.contains("repos/o/r"), "{calls}");
        let expected = format!("Gitea rate limit reached for {paused}.");
        assert_eq!(snapshot.error.as_deref(), Some(expected.as_str()));
        STATUS_PAUSES.lock().unwrap().remove(&paused);
    }

    #[test]
    #[cfg(unix)]
    fn status_probe_rechecks_candidate_pause_before_probing() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let host = "paused-candidate-541.example";
        let program = dir.path().join("tea");
        let script = r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"g","url":"https://HOST/gitea","ssh_host":"HOST"},{"name":"f","url":"https://HOST/forgejo","ssh_host":"HOST"}]\n';;
  "api --login g -i repos/o/r") : > probing; i=0; while [ ! -f resume ]; do sleep 0.05; i=$((i+1)); [ $i -ge 200 ] && exit 1; done; printf 'HTTP/1.1 200 OK\r\n\r\n{}';;
  "api --login f -i repos/o/r") printf 'HTTP/1.1 200 OK\r\n\r\n{}';;
  *) exit 1;;
esac
"#
        .replace("HOST", host);
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let tea = Tea {
            program: &program,
            cwd: dir.path(),
        };
        let second = installation_base(&format!("https://{host}/forgejo")).unwrap();
        let (result, probing_started) = std::thread::scope(|scope| {
            let handle = scope
                .spawn(|| tea.login_with_selection_paused(host, None, Some("o/r"), false, true));
            let probing = dir.path().join("probing");
            let deadline = Instant::now() + Duration::from_secs(10);
            while !probing.exists() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(10));
            }
            let started = probing.exists();
            if started {
                pause_status_origin(&second, Some(60));
            }
            fs::write(dir.path().join("resume"), b"").unwrap();
            let result = handle.join().unwrap();
            (result, started)
        });
        STATUS_PAUSES.lock().unwrap().remove(&second);
        assert!(probing_started, "first candidate probe never started");
        match result {
            Err(StatusLoginError::Paused(message)) => {
                assert_eq!(message, format!("Gitea rate limit reached for {second}."))
            }
            Err(StatusLoginError::Auth(_)) | Ok(_) => {
                panic!("expected paused login error")
            }
        }
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(
            calls
                .lines()
                .any(|line| line == "api --login g -i repos/o/r"),
            "{calls}"
        );
        assert!(
            !calls
                .lines()
                .any(|line| line == "api --login f -i repos/o/r"),
            "{calls}"
        );
    }

    #[test]
    fn retry_after_accepts_http_date_and_seconds() {
        let date = "Wed, 21 Oct 2015 07:28:00 GMT";
        assert_eq!(retry_delay(date, 1_445_412_420), Some(60));
        assert_eq!(retry_delay(date, 1_445_412_481), Some(0));
        assert_eq!(retry_delay("123", 1_445_412_420), Some(123));
        assert_eq!(retry_delay("invalid", 0), None);
    }

    #[test]
    fn rate_limit_pause_and_probe_are_shared_only_within_an_origin() {
        let base = "https://forge.example:8443";
        let same = "https://FORGE.example:8443/";
        let other = "https://forge.example:9443";
        let http = "http://forge.example:8443";
        let poll = StatusPoll::begin(base).unwrap();
        pause_status_origin(&poll.origin, Some(60));
        assert!(StatusPoll::begin(same).is_err());
        assert!(StatusPoll::begin("https://forge.example:8443/other").is_ok());
        assert!(StatusPoll::begin(other).is_ok());
        assert!(StatusPoll::begin(http).is_ok());

        STATUS_PAUSES
            .lock()
            .unwrap()
            .get_mut(&poll.origin)
            .unwrap()
            .until = Some(Instant::now());
        drop(poll);
        let probe = StatusPoll::begin(same).unwrap();
        assert!(StatusPoll::begin(base).is_err());
        assert!(StatusPoll::begin("https://forge.example:8443/other").is_ok());
        assert!(StatusPoll::begin(other).is_ok());
        probe.success();
        assert!(StatusPoll::begin(base).is_ok());
    }

    #[test]
    fn rfc850_two_digit_year_is_relative_to_now() {
        let now = 1_797_465_600; // 2026-12-17T00:00:00Z
        assert_eq!(
            retry_delay("Saturday, 06-Dec-70 08:49:37 GMT", now),
            Some(1_387_615_777)
        );
        assert_eq!(retry_delay("Tuesday, 06-Dec-77 08:49:37 GMT", now), Some(0));
    }

    #[test]
    fn rfc850_two_digit_year_uses_timestamp_boundary() {
        let now = 1_797_465_600; // 2026-12-17T00:00:00Z
        // 2076-12-18 is more than 50 years after now, so it resolves to 1976.
        assert_eq!(
            retry_delay("Saturday, 18-Dec-76 08:49:37 GMT", now),
            Some(0)
        );
        // Exactly 50 years after now is still within range and remains future.
        assert_eq!(
            retry_delay("Thursday, 17-Dec-76 00:00:00 GMT", now),
            Some(1_577_923_200)
        );
        // Cross-century candidate: in 2090, 05 resolves to 2105, not 2005.
        let now_2090 = 3_786_912_000; // 2090-01-01T00:00:00Z
        assert_eq!(
            retry_delay("Saturday, 05-Dec-05 08:49:37 GMT", now_2090),
            Some(502_534_177)
        );
    }

    #[test]
    #[cfg(unix)]
    fn check_details_reads_head_sha_from_explicit_repository() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("tea");
        fs::write(
            &program,
            r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"alice","url":"https://forge.example"}]\n';;
  "api --login alice -i repos/o/r/pulls/7") printf '{"head":{"sha":"goodsha"}}\n';;
  "api --login alice -i repos/o/r/commits/goodsha/status") printf '{"statuses":[{"id":5,"status":"success","context":"ci"}]}\n';;
  *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let tea = Tea {
            program: &program,
            cwd: dir.path(),
        };
        let request = CheckoutForgeGetCheckDetailsRequest {
            cwd: dir.path().to_string_lossy().into_owned(),
            repo_owner: Some("o".into()),
            repo_name: Some("r".into()),
            check_run_id: Some(5),
            workflow_run_id: None,
            change_request_number: Some(7),
            request_id: "req".into(),
        };
        let details = tea
            .check_details("forge.example", dir.path(), &request)
            .unwrap();
        assert_eq!(details.check_run_id, 5);
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(
            calls
                .lines()
                .any(|line| line == "api --login alice -i repos/o/r/pulls/7"),
            "{calls}"
        );
        assert!(
            !calls.lines().any(|line| line.starts_with("pr ")),
            "{calls}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn checkout_target_prefers_upstream_remote_for_fork() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(
            dir.path().join(".git/config"),
            "[remote \"origin\"]\n\turl = https://forge.example/forker/app.git\n[remote \"upstream\"]\n\turl = https://forge.example/acme/app.git\n",
        )
        .unwrap();
        let program = dir.path().join("tea");
        fs::write(
            &program,
            r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"alice","url":"https://forge.example"}]\n';;
  "api --login alice -i repos/forker/app") printf '{"parent":{"full_name":"acme/app"}}\n';;
  "api --login alice -i repos/forker/app/pulls/42") printf '{"head":{"sha":"abc"}}\n';;
  "api --login alice -i repos/acme/app/pulls/42") printf '{"head":{"ref":"feature","sha":"abc","repo":{"id":2,"owner":{"login":"forker"},"ssh_url":"git@forge.example:forker/app.git","html_url":"https://forge.example/forker/app"}},"base":{"ref":"main","repo":{"id":1}},"flow":0}\n';;
  *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let target = checkout_target(
            &program,
            dir.path(),
            "gitea",
            "forge.example",
            "https://forge.example/forker/app.git",
            42,
            None,
        )
        .unwrap();
        assert_eq!(target.head_ref, "feature");
        assert_eq!(target.base_ref, "main");
        assert_eq!(
            target
                .checkout_refs
                .iter()
                .map(|r| (r.remote_name.as_deref(), r.remote_ref.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (Some("upstream"), "refs/pull/42/head"),
                (Some("origin"), "refs/pull/42/head"),
            ]
        );
        assert_eq!(
            target
                .checkout_refs
                .iter()
                .map(|r| (r.remote_name.as_deref(), r.expected_sha.as_deref()))
                .collect::<Vec<_>>(),
            vec![(Some("upstream"), None), (Some("origin"), Some("abc"))]
        );
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        let first_pull = calls
            .lines()
            .find(|line| line.contains("/pulls/42"))
            .unwrap();
        assert_eq!(first_pull, "api --login alice -i repos/acme/app/pulls/42");
        // The origin lookup only validates the fallback ref SHA.
        assert!(
            calls
                .lines()
                .any(|line| line == "api --login alice -i repos/forker/app/pulls/42"),
            "{calls}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn checkout_target_prefers_origin_when_upstream_is_not_parent() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(
            dir.path().join(".git/config"),
            "[remote \"origin\"]\n\turl = https://forge.example/forker/app.git\n[remote \"upstream\"]\n\turl = https://forge.example/acme/app.git\n",
        )
        .unwrap();
        let program = dir.path().join("tea");
        fs::write(
            &program,
            r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"alice","url":"https://forge.example"}]\n';;
  "api --login alice -i repos/forker/app") printf '{"full_name":"forker/app"}\n';;
  "api --login alice -i repos/forker/app/pulls/42") printf '{"head":{"ref":"feature","sha":"abc","repo":{"id":2,"owner":{"login":"forker"},"ssh_url":"git@forge.example:forker/app.git","html_url":"https://forge.example/forker/app"}},"base":{"ref":"main","repo":{"id":2}},"flow":0}\n';;
  "api --login alice -i repos/acme/app/pulls/42") printf '{"head":{"ref":"upstream-feature","sha":"abc","repo":{"id":1,"owner":{"login":"acme"}}},"base":{"ref":"main","repo":{"id":1}},"flow":0}\n';;
  *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let target = checkout_target(
            &program,
            dir.path(),
            "gitea",
            "forge.example",
            "https://forge.example/forker/app.git",
            42,
            None,
        )
        .unwrap();
        assert_eq!(target.head_ref, "feature");
        assert_eq!(target.base_ref, "main");
        assert_eq!(
            target
                .checkout_refs
                .iter()
                .map(|r| (r.remote_name.as_deref(), r.remote_ref.as_str()))
                .collect::<Vec<_>>(),
            vec![
                (Some("origin"), "refs/pull/42/head"),
                (Some("origin"), "refs/heads/feature"),
                (Some("upstream"), "refs/pull/42/head"),
            ]
        );
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        let first_pull = calls
            .lines()
            .find(|line| line.contains("/pulls/42"))
            .unwrap();
        assert_eq!(first_pull, "api --login alice -i repos/forker/app/pulls/42");
        // The upstream lookup only validates the fallback ref SHA.
        assert!(
            calls
                .lines()
                .any(|line| line == "api --login alice -i repos/acme/app/pulls/42"),
            "{calls}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn ssh_checkout_reads_pull_request_with_probed_login() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(
            dir.path().join(".git/config"),
            "[remote \"origin\"]\n\turl = git@h:o/r.git\n",
        )
        .unwrap();
        let program = dir.path().join("tea");
        fs::write(
            &program,
            r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"g","url":"https://h/gitea","ssh_host":"h"},{"name":"f","url":"https://h/forgejo","ssh_host":"h"}]\n';;
  "api --login g -i repos/o/r") printf 'HTTP/1.1 404 Not Found\r\n\r\n{}';;
  "api --login f -i repos/o/r") printf 'HTTP/1.1 200 OK\r\n\r\n{}';;
  "api --login f -i repos/o/r/pulls/42") printf '{"head":{"ref":"feature","sha":"abc","repo":{"id":2,"owner":{"login":"me"}}},"base":{"ref":"main","repo":{"id":1}},"flow":0}\n';;
  *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let target = checkout_target(
            &program,
            dir.path(),
            "gitea",
            "h",
            "git@h:o/r.git",
            42,
            None,
        )
        .unwrap();
        assert_eq!(target.head_ref, "feature");
        assert_eq!(target.base_ref, "main");
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(
            calls
                .lines()
                .any(|line| line == "api --login f -i repos/o/r/pulls/42"),
            "{calls}"
        );
        assert!(
            !calls.lines().any(|line| line.starts_with("pr ")),
            "{calls}"
        );
        assert!(
            !calls.lines().any(|line| line.starts_with("api -i repos/")),
            "{calls}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn write_login_requires_exact_https_installation() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(
            dir.path().join(".git/config"),
            "[remote \"origin\"]\n\turl = https://h/forgejo/o/r.git\n",
        )
        .unwrap();
        let program = dir.path().join("tea");
        fs::write(
            &program,
            r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"g","url":"https://h/gitea"}]\n';;
  *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let tea = Tea {
            program: &program,
            cwd: dir.path(),
        };
        assert_eq!(tea.login_for_origin("h"), None);
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert_eq!(calls.lines().collect::<Vec<_>>(), ["login list -o json"]);
    }

    #[test]
    #[cfg(unix)]
    fn write_login_skips_ambiguous_ssh_probe() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(
            dir.path().join(".git/config"),
            "[remote \"origin\"]\n\turl = git@h:o/r.git\n",
        )
        .unwrap();
        let program = dir.path().join("tea");
        fs::write(
            &program,
            r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"g","url":"https://h/gitea","ssh_host":"h"},{"name":"f","url":"https://h/forgejo","ssh_host":"h"}]\n';;
  "api --login g -i repos/o/r") printf 'HTTP/1.1 200 OK\r\n\r\n{}';;
  "api --login f -i repos/o/r") printf 'HTTP/1.1 200 OK\r\n\r\n{}';;
  *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let tea = Tea {
            program: &program,
            cwd: dir.path(),
        };
        assert_eq!(tea.login_for_origin("h"), None);
    }

    #[test]
    #[cfg(unix)]
    fn checkout_target_resolves_ssh_upstream_on_https_origin_host() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(
            dir.path().join(".git/config"),
            "[remote \"origin\"]\n\turl = https://forge.example/forker/app.git\n[remote \"upstream\"]\n\turl = git@forge.example:acme/app.git\n",
        )
        .unwrap();
        let program = dir.path().join("tea");
        fs::write(
            &program,
            r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"alice","url":"https://forge.example"}]\n';;
  "api --login alice -i repos/forker/app") printf '{"parent":{"full_name":"acme/app"}}\n';;
  "api --login alice -i repos/acme/app/pulls/42") printf '{"head":{"ref":"feature","sha":"abc","repo":{"id":2,"owner":{"login":"forker"},"ssh_url":"git@forge.example:forker/app.git","html_url":"https://forge.example/forker/app"}},"base":{"ref":"main","repo":{"id":1}},"flow":0}\n';;
  *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let target = checkout_target(
            &program,
            dir.path(),
            "gitea",
            "forge.example",
            "https://forge.example/forker/app.git",
            42,
            None,
        )
        .unwrap();
        assert_eq!(target.head_ref, "feature");
        assert_eq!(
            target
                .checkout_refs
                .iter()
                .map(|r| (r.remote_name.as_deref(), r.remote_ref.as_str()))
                .collect::<Vec<_>>(),
            vec![(Some("upstream"), "refs/pull/42/head")]
        );
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(
            calls
                .lines()
                .any(|line| line == "api --login alice -i repos/acme/app/pulls/42"),
            "{calls}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn checkout_target_ignores_ssh_upstream_on_other_host() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(
            dir.path().join(".git/config"),
            "[remote \"origin\"]\n\turl = https://forge.example/forker/app.git\n[remote \"upstream\"]\n\turl = git@other.example:acme/app.git\n",
        )
        .unwrap();
        let program = dir.path().join("tea");
        fs::write(
            &program,
            r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"alice","url":"https://forge.example"}]\n';;
  "api --login alice -i repos/forker/app") printf '{"parent":{"full_name":"acme/app"}}\n';;
  "api --login alice -i repos/forker/app/pulls/42") printf '{"head":{"ref":"feature","sha":"abc","repo":{"id":2,"owner":{"login":"forker"}}},"base":{"ref":"main","repo":{"id":2}},"flow":0}\n';;
  *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let target = checkout_target(
            &program,
            dir.path(),
            "gitea",
            "forge.example",
            "https://forge.example/forker/app.git",
            42,
            None,
        )
        .unwrap();
        assert_eq!(target.head_ref, "feature");
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(!calls.contains("repos/acme/app"), "{calls}");
    }

    #[test]
    #[cfg(unix)]
    fn checkout_target_probes_ssh_upstream_installation_independently() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        assert!(
            std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir.path())
                .status()
                .unwrap()
                .success()
        );
        fs::write(
            dir.path().join(".git/config"),
            "[remote \"origin\"]\n\turl = https://h:3000/forker/app.git\n[remote \"upstream\"]\n\turl = git@h:acme/app.git\n",
        )
        .unwrap();
        let program = dir.path().join("tea");
        fs::write(
            &program,
            r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"g","url":"https://h/","ssh_host":"h"},{"name":"f","url":"https://h:3000/","ssh_host":"h"}]\n';;
  "api --login g -i repos/acme/app") printf 'HTTP/1.1 200 OK\r\n\r\n{}';;
  "api --login f -i repos/acme/app") printf 'HTTP/1.1 404 Not Found\r\n\r\n{}';;
  "api --login f -i repos/forker/app") printf '{"parent":{"full_name":"acme/app"}}\n';;
  "api --login g -i repos/acme/app/pulls/42") printf '{"head":{"ref":"upstream-feature","sha":"abc","repo":{"id":2,"owner":{"login":"acme"}}},"base":{"ref":"main","repo":{"id":1}},"flow":0}\n';;
  *) exit 1;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let target = checkout_target(
            &program,
            dir.path(),
            "gitea",
            "h",
            "https://h:3000/forker/app.git",
            42,
            None,
        )
        .unwrap();
        assert_eq!(target.head_ref, "upstream-feature");
        assert_eq!(
            target
                .checkout_refs
                .iter()
                .map(|r| (r.remote_name.as_deref(), r.remote_ref.as_str()))
                .collect::<Vec<_>>(),
            vec![(Some("upstream"), "refs/pull/42/head")]
        );
        let calls = fs::read_to_string(dir.path().join("calls")).unwrap();
        assert!(
            calls
                .lines()
                .any(|line| line == "api --login g -i repos/acme/app/pulls/42"),
            "{calls}"
        );
        assert!(
            !calls
                .lines()
                .any(|line| line == "api --login f -i repos/acme/app/pulls/42"),
            "{calls}"
        );
        assert!(
            calls
                .lines()
                .any(|line| line == "api --login g -i repos/acme/app"),
            "{calls}"
        );
        assert!(
            calls
                .lines()
                .any(|line| line == "api --login f -i repos/acme/app"),
            "{calls}"
        );
    }

    #[test]
    #[cfg(unix)]
    fn checkout_fallback_requires_matching_pull_head_sha() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let run = |origin_sha: &str| {
            let dir = tempfile::tempdir().unwrap();
            assert!(
                std::process::Command::new("git")
                    .args(["init", "-q"])
                    .current_dir(dir.path())
                    .status()
                    .unwrap()
                    .success()
            );
            fs::write(
                dir.path().join(".git/config"),
                "[remote \"origin\"]\n\turl = https://forge.example/forker/app.git\n[remote \"upstream\"]\n\turl = https://forge.example/acme/app.git\n",
            )
            .unwrap();
            let program = dir.path().join("tea");
            let script = r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
  "login list -o json") printf '[{"name":"alice","url":"https://forge.example"}]\n';;
  "api --login alice -i repos/forker/app") printf '{"parent":{"full_name":"acme/app"}}\n';;
  "api --login alice -i repos/forker/app/pulls/42") printf '{"head":{"sha":"ORIGIN_SHA"}}\n';;
  "api --login alice -i repos/acme/app/pulls/42") printf '{"head":{"ref":"feature","sha":"upstream-sha","repo":{"id":2,"owner":{"login":"forker"}}},"base":{"ref":"main","repo":{"id":1}},"flow":0}\n';;
  *) exit 1;;
esac
"#
            .replace("ORIGIN_SHA", origin_sha);
            fs::write(&program, script).unwrap();
            fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
            checkout_target(
                &program,
                dir.path(),
                "gitea",
                "forge.example",
                "https://forge.example/forker/app.git",
                42,
                None,
            )
            .unwrap()
        };
        let refs = |target: &ChangeRequestCheckoutTarget| {
            target
                .checkout_refs
                .iter()
                .map(|r| (r.remote_name.clone(), r.remote_ref.clone()))
                .collect::<Vec<_>>()
        };
        let mismatch = run("origin-sha");
        assert_eq!(
            refs(&mismatch),
            vec![(Some("upstream".into()), "refs/pull/42/head".into())]
        );
        let matches = run("upstream-sha");
        assert_eq!(
            refs(&matches),
            vec![
                (Some("upstream".into()), "refs/pull/42/head".into()),
                (Some("origin".into()), "refs/pull/42/head".into()),
            ]
        );
    }

    #[test]
    fn retry_after_accepts_all_http_dates() {
        for date in [
            "Sun, 06 Nov 1994 08:49:37 GMT",
            "Sunday, 06-Nov-94 08:49:37 GMT",
            "Sun Nov  6 08:49:37 1994",
        ] {
            assert_eq!(retry_delay(date, 0), Some(784_111_777), "{date}");
        }
    }

    #[test]
    fn recovery_waits_for_pre_pause_polls() {
        let base = "https://drain-437.example";
        let old = StatusPoll::begin(base).unwrap();
        let limited = StatusPoll::begin(base).unwrap();
        pause_status_origin(&limited.origin, Some(1));
        drop(limited);
        STATUS_PAUSES
            .lock()
            .unwrap()
            .get_mut(&old.origin)
            .unwrap()
            .until = Some(Instant::now());
        assert!(StatusPoll::begin(base).is_err());
        assert!(assert_status_origin_available(&old.origin).is_err());
        drop(old);
        let probe = StatusPoll::begin(base).unwrap();
        assert!(probe.probe);
        probe.success();
    }

    #[test]
    fn recovery_allows_one_poll_until_success() {
        let base = "https://recovery-411.example";
        let origin = installation_base(base).unwrap();
        let expire = || {
            STATUS_PAUSES
                .lock()
                .unwrap()
                .get_mut(&origin)
                .unwrap()
                .until = Some(Instant::now())
        };
        pause_status_origin(&origin, Some(60));
        assert!(StatusPoll::begin(base).is_err());
        expire();
        let probe = StatusPoll::begin(base).unwrap();
        assert!(StatusPoll::begin(base).is_err());
        assert!(assert_status_origin_available(&origin).is_ok());
        pause_status_origin(&origin, Some(60));
        drop(probe);
        assert!(StatusPoll::begin(base).is_err());
        expire();
        let probe = StatusPoll::begin(base).unwrap();
        assert!(StatusPoll::begin(base).is_err());
        probe.success();
        let _first = StatusPoll::begin(base).unwrap();
        let _second = StatusPoll::begin(base).unwrap();
    }

    #[test]
    #[cfg(unix)]
    fn paused_status_read_skips_tea_and_honors_retry_after() {
        use std::{fs, os::unix::fs::PermissionsExt};
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("tea");
        fs::write(&program, "#!/bin/sh\necho called >> calls\nprintf 'HTTP/1.1 429 Too Many Requests\\nrEtRy-AfTeR: 123\\n\\n'\n").unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let base = "https://status-pause-387.example";
        let poll = StatusPoll::begin(base).unwrap();
        let tea = Tea {
            program: &program,
            cwd: dir.path(),
        };
        let read = tea.status_read(&poll);
        let start = Instant::now();
        assert!(
            read.api::<Value>("login", "/repos/o/r")
                .unwrap_err()
                .contains("429")
        );
        let until = STATUS_PAUSES.lock().unwrap()[&poll.origin].until.unwrap();
        assert!(until >= start + Duration::from_secs(123));
        assert!(until <= Instant::now() + Duration::from_secs(123));
        assert!(
            read.api::<Value>("login", "/repos/o/r")
                .unwrap_err()
                .contains("rate limit")
        );
        assert_eq!(
            fs::read_to_string(dir.path().join("calls")).unwrap(),
            "called\n"
        );
    }

    #[test]
    fn waiting_fork_run_requires_approval_before_tasks_exist() {
        let statuses =
            [json!({"id": 1, "status": "pending", "target_url": "/a/b/actions/runs/42/jobs/0"})];
        let checks = approval_checks(check_sources(&statuses, &[], "abc"), "abc", || {
            Some(vec![json!({
                "id": 42, "commit_sha": "abc", "status": "waiting",
                "pull_requests": [{"head": {"repo": {"id": 2}}, "base": {"repo": {"id": 1}}}]
            })])
        });
        assert_eq!(checks[0].status, Check::Pending);
        assert_eq!(checks[0].traits, Some(vec!["action_required".into()]));
    }

    #[test]
    fn latest_execution_keeps_siblings_and_independent_workflows() {
        let tasks = [
            json!({"id":2,"head_sha":"a","status":"success","workflow_id":"ci","run_number":2}),
            json!({"id":9,"head_sha":"a","status":"failure","workflow_id":"ci","run_number":1}),
            json!({"id":3,"head_sha":"a","status":"success","workflow_id":"ci","run_number":2}),
            json!({"id":4,"head_sha":"a","status":"success","workflow_id":"docs","run_number":1}),
            json!({"id":5,"head_sha":"b","status":"failure","workflow_id":"ci","run_number":3}),
        ];
        let ids: Vec<_> = check_sources(&[], &tasks, "a")
            .into_iter()
            .filter_map(|(item, task)| check(item, task)?.workflow_run_id)
            .collect();
        assert_eq!(ids, [2, 3, 4]);
    }

    #[test]
    fn legacy_tasks_use_name_timestamp_and_url_run_id() {
        let tasks = [
            json!({"id":9,"head_sha":"a","status":"failure","name":"ci","url":"/actions/runs/1"}),
            json!({"id":2,"head_sha":"a","status":"success","display_title":"ci",
                "run_started_at":"2025-01-01T00:00:00Z","url":"/actions/runs/2"}),
            json!({"id":3,"head_sha":"a","status":"success","name":"ci","url":"/actions/runs/2/jobs/0"}),
        ];
        let ids: Vec<_> = check_sources(&[], &tasks, "a")
            .into_iter()
            .map(|(item, _)| &item["id"])
            .collect();
        assert_eq!(ids, [&json!(2), &json!(3)]);
    }
}
