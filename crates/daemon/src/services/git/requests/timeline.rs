//! `pull_request_timeline_request`: the reviews and comments of a pull request (upstream
//! `getPullRequestTimeline` of `github-service.ts`; GitLab's is in `gitlab.rs` and Gitea's in
//! `gitea/timeline.rs`).

use std::path::PathBuf;
use std::sync::LazyLock;

use paseo_core::workspace_provisioning::expand_tilde;
use paseo_protocol::{
    OptionalNullable, PullRequestTimelineError, PullRequestTimelineErrorKind as ErrorKind,
    PullRequestTimelineItem, PullRequestTimelineKind as Kind, PullRequestTimelineLocation,
    PullRequestTimelineRequest, PullRequestTimelineResponse,
    PullRequestTimelineReviewState as ReviewState, SessionOutboundMessage,
};
use regex::Regex;
use serde_json::Value;

use super::super::GitRuntimeService;
use super::super::forge::{ForgeAuthState, ForgeTarget, GhCli, GhError, parse_time};
use super::super::gitea::Tea;
use super::super::gitlab;
use super::check_details::origin_target;
use crate::router::SessionContext;

const QUERY: &str = include_str!("pull_request_timeline.graphql");

/// What a forge knows about a pull request's activity.
#[derive(Debug, Default)]
pub(in crate::services::git) struct Timeline {
    pub items: Vec<PullRequestTimelineItem>,
    pub truncated: bool,
}

/// Why it could not be read, and the state of the forge's login if that is the reason.
#[derive(Debug)]
pub(in crate::services::git) struct Failure {
    pub error: PullRequestTimelineError,
    pub auth: Option<ForgeAuthState>,
}

impl Failure {
    pub fn new(kind: ErrorKind, message: impl Into<String>) -> Self {
        Self {
            error: PullRequestTimelineError {
                kind,
                message: message.into(),
            },
            auth: None,
        }
    }

    fn github(error: &GhError) -> Self {
        let message = error.detail();
        let text = message.to_lowercase();
        let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
        let auth = match error {
            GhError::Missing => Some(ForgeAuthState::CliMissing),
            _ if error.is_auth_failure() => Some(ForgeAuthState::Unauthenticated),
            GhError::Command { .. } => None,
        };
        let kind = if has(&[
            "could not resolve to a pullrequest",
            "pull request not found",
            "pullrequest not found",
        ]) {
            ErrorKind::NotFound
        } else if has(&[
            "forbidden",
            "resource not accessible",
            "permission",
            "access denied",
            "requires authentication",
            "http 403",
        ]) {
            ErrorKind::Forbidden
        } else {
            ErrorKind::Unknown
        };
        Self {
            auth,
            ..Self::new(kind, message)
        }
    }
}

impl GitRuntimeService {
    pub(crate) async fn handle_pull_request_timeline(
        &self,
        ctx: &SessionContext,
        request: PullRequestTimelineRequest,
    ) {
        let (cwd, request_id) = (request.cwd.clone(), request.request_id.clone());
        let pr_number = Some(request.pr_number.clone());
        let (timeline, failure) = match self.pull_request_timeline(request).await {
            Ok(timeline) => (timeline, None),
            Err(failure) => (Timeline::default(), Some(failure)),
        };
        let auth = failure.as_ref().and_then(|failure| failure.auth);
        let payload = Box::new(PullRequestTimelineResponse {
            cwd,
            pr_number,
            items: timeline.items,
            truncated: timeline.truncated,
            // Older clients only understand this flag, and would hide any other error behind it.
            github_features_enabled: auth.is_none(),
            auth_state: auth.map(|auth| auth.as_str().to_owned()),
            error: failure.map(|failure| failure.error),
            request_id,
        });
        ctx.send_session(SessionOutboundMessage::PullRequestTimelineResponse { payload })
            .await;
    }

    async fn pull_request_timeline(
        &self,
        request: PullRequestTimelineRequest,
    ) -> Result<Timeline, Failure> {
        let unknown = |message: String| Failure::new(ErrorKind::Unknown, message);
        let segment = |value: &str| {
            !value.is_empty()
                && value
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        };
        let number = request
            .pr_number
            .as_u64()
            .filter(|number| *number > 0)
            .filter(|_| segment(&request.repo_owner) && segment(&request.repo_name))
            .ok_or_else(|| {
                unknown("Pull request timeline request has invalid PR identity".to_owned())
            })?;
        let _permit = self
            .inner
            .forge_permits
            .acquire()
            .await
            .map_err(|error| unknown(error.to_string()))?;
        let inner = self.inner.clone();
        tokio::task::spawn_blocking(move || {
            let cwd = PathBuf::from(expand_tilde(&request.cwd));
            match origin_target(&inner, &cwd) {
                ForgeTarget::GitHub { web_host } => {
                    let gh = GhCli {
                        program: &inner.gh_program,
                        cwd: &cwd,
                        host: &web_host,
                    };
                    github(&gh, &request, number)
                }
                ForgeTarget::GitLab { web_host } => {
                    gitlab::timeline(&inner.glab_program, &cwd, &web_host, number)
                }
                ForgeTarget::Gitea { web_host, .. } => Tea {
                    program: &inner.tea_program,
                    cwd: &cwd,
                }
                .timeline(&web_host, &request, number),
                _ => Err(Failure {
                    auth: Some(ForgeAuthState::NoRemote),
                    ..Failure::new(
                        ErrorKind::Unknown,
                        "No supported forge remote is configured for this workspace",
                    )
                }),
            }
        })
        .await
        .map_err(|error| unknown(error.to_string()))?
    }
}

fn github(
    gh: &GhCli<'_>,
    request: &PullRequestTimelineRequest,
    number: u64,
) -> Result<Timeline, Failure> {
    let query = format!("query={QUERY}");
    let owner = format!("owner={}", request.repo_owner);
    let name = format!("name={}", request.repo_name);
    let number = format!("number={number}");
    let args = [
        "api", "graphql", "-f", &query, "-f", &owner, "-f", &name, "-F", &number,
    ];
    let stdout = gh.run(&args).map_err(|error| Failure::github(&error))?;
    let response: Value = serde_json::from_str(&stdout)
        .map_err(|error| Failure::new(ErrorKind::Unknown, error.to_string()))?;
    response
        .pointer("/data/repository/pullRequest")
        .filter(|pull_request| !pull_request.is_null())
        .map(github_timeline)
        .ok_or_else(|| Failure::new(ErrorKind::NotFound, "Pull request not found"))
}

fn nodes(connection: &Value) -> &[Value] {
    connection["nodes"].as_array().map_or(&[], Vec::as_slice)
}

fn github_timeline(pull_request: &Value) -> Timeline {
    let [reviews, comments, threads] =
        ["reviews", "comments", "reviewThreads"].map(|key| &pull_request[key]);
    let more = |connection: &Value| connection["pageInfo"]["hasNextPage"] == true;
    let truncated = [reviews, comments, threads].into_iter().any(more)
        || nodes(threads)
            .iter()
            .any(|thread| more(&thread["comments"]));
    let mut items: Vec<_> = nodes(reviews).iter().filter_map(github_review).collect();
    for thread in nodes(threads) {
        let location = PullRequestTimelineLocation {
            path: string(&thread["path"]),
            line: thread["line"].as_u64(),
            start_line: thread["startLine"].as_u64(),
            thread_id: Some(string(&thread["id"])).filter(|id| !id.is_empty()),
            is_resolved: Some(thread["isResolved"] == true),
            is_outdated: Some(thread["isOutdated"] == true),
        };
        items.extend(nodes(&thread["comments"]).iter().map(|comment| {
            let review = string(&comment["pullRequestReview"]["id"]);
            PullRequestTimelineItem {
                review_id: Some(review).filter(|id| !id.is_empty()),
                location: Some(location.clone()),
                ..github_item(comment, "createdAt")
            }
        }));
    }
    items.extend(
        nodes(comments)
            .iter()
            .map(|comment| github_item(comment, "createdAt")),
    );
    sort(&mut items);
    Timeline { items, truncated }
}

/// Upstream `compareTimelineItems`.
pub(in crate::services::git) fn sort(items: &mut [PullRequestTimelineItem]) {
    items.sort_by(|a, b| (a.created_at, &a.id).cmp(&(b.created_at, &b.id)));
}

fn string(value: &Value) -> String {
    value.as_str().unwrap_or_default().to_owned()
}

fn github_item(node: &Value, time: &str) -> PullRequestTimelineItem {
    let author = &node["author"];
    let url = |key: &str| match author[key].as_str() {
        Some(url) => OptionalNullable::Value(url.to_owned()),
        None => OptionalNullable::Null,
    };
    PullRequestTimelineItem {
        id: string(&node["id"]),
        author: author["login"].as_str().unwrap_or("unknown").to_owned(),
        author_url: url("url"),
        avatar_url: url("avatarUrl"),
        body: display_body(string(&node["body"]), &string(&node["bodyHTML"])),
        created_at: parse_time(node[time].as_str()),
        url: string(&node["url"]),
        ..Default::default()
    }
}

/// The images `source` shows: where each address is, and the address itself.
fn images(source: &str, markdown: bool) -> Vec<(std::ops::Range<usize>, String)> {
    static HTML: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?is)<img\b[^>]*\bsrc\s*=\s*(?:"([^"]*)"|'([^']*)')[^>]*>"#).unwrap()
    });
    static MARKDOWN: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"!\[[^\]]*\]\(\s*([^\s)]+)(?:\s+["'][^)]*["'])?\s*\)"#).unwrap()
    });
    let html = HTML
        .captures_iter(source)
        .filter_map(|found| found.get(1).or_else(|| found.get(2)))
        .map(|at| {
            let url = at.as_str().replace("&amp;", "&").replace("&quot;", "\"");
            let url = url.replace("&#39;", "'").replace("&lt;", "<");
            (at.range(), url.replace("&gt;", ">"))
        });
    let mut images: Vec<_> = html.filter(|(_, url)| !url.is_empty()).collect();
    if markdown {
        let found = MARKDOWN.captures_iter(source);
        images.extend(found.map(|found| (found.get(1).unwrap().range(), found[1].to_owned())));
        images.sort_by_key(|(range, _)| range.start);
    }
    images
}

/// Upstream `normalizeGitHubTimelineBody`: an uploaded image can only be read at the address
/// GitHub renders it with, so that one replaces the address its author wrote.
fn display_body(body: String, html: &str) -> String {
    let written = images(&body, true);
    let rendered = images(html, false);
    let uploaded = |url: &str| url.starts_with("https://github.com/user-attachments/assets/");
    let readable = |url: &str| {
        ["camo", "private-user-images"].iter().any(|host| {
            url.strip_prefix("https://")
                .and_then(|url| url.strip_prefix(host))
                .is_some_and(|url| url.starts_with(".githubusercontent.com/"))
        })
    };
    if written.is_empty()
        || written.len() != rendered.len()
        || !written.iter().all(|(_, url)| uploaded(url))
        || !rendered.iter().all(|(_, url)| readable(url))
    {
        return body;
    }
    let mut result = String::with_capacity(body.len());
    let mut cursor = 0;
    for ((range, _), (_, url)) in written.iter().zip(&rendered) {
        result.push_str(&body[cursor..range.start]);
        result.push_str(url);
        cursor = range.end;
    }
    result.push_str(&body[cursor..]);
    result
}

fn github_review(node: &Value) -> Option<PullRequestTimelineItem> {
    let item = github_item(node, "submittedAt");
    let state = match node["state"].as_str() {
        Some("APPROVED") => ReviewState::Approved,
        Some("CHANGES_REQUESTED") => ReviewState::ChangesRequested,
        Some("COMMENTED") => ReviewState::Commented,
        // A pending or dismissed review only matters for what it says.
        _ if item.body.trim().is_empty() => return None,
        _ => ReviewState::Commented,
    };
    Some(PullRequestTimelineItem {
        kind: Kind::Review,
        review_state: Some(state),
        ..item
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uploaded_images_use_the_address_github_renders() {
        let asset = "https://github.com/user-attachments/assets/1";
        let shown = "https://private-user-images.githubusercontent.com/1.png?a=1&b=2";
        let html = |url: &str| {
            format!(
                r#"<p><img alt="x" src="{}"></p>"#,
                url.replace('&', "&amp;")
            )
        };
        for body in [
            format!("See ![shot]({asset} \"t\") here"),
            format!("See <img width='3' src='{asset}'> here"),
        ] {
            assert_eq!(
                display_body(body.clone(), &html(shown)),
                body.replace(asset, shown)
            );
            // Nothing is replaced unless every image is accounted for.
            for other in [String::new(), html(asset), html(shown).repeat(2)] {
                assert_eq!(display_body(body.clone(), &other), body);
            }
        }
        let elsewhere = "![x](https://example.com/a.png)".to_owned();
        assert_eq!(display_body(elsewhere.clone(), &html(shown)), elsewhere);
    }
}
