//! Upstream `getPullRequestTimeline` of `gitea-service.ts`: the comments, reviews and inline
//! review comments of a pull request.
use paseo_protocol::{
    OptionalNullable, PullRequestTimelineErrorKind as ErrorKind, PullRequestTimelineItem,
    PullRequestTimelineKind as Kind, PullRequestTimelineLocation, PullRequestTimelineRequest,
    PullRequestTimelineReviewState as ReviewState,
};
use serde_json::Value;

use super::super::forge::parse_time;
use super::super::requests::{Failure, Timeline, sort_timeline as sort};
use super::{Tea, TeaRead, repo_path};

const PAGE_SIZE: usize = 50;
const MAX_PAGES: usize = 4;
/// Each review's comments take a `tea` process of their own.
const CONCURRENCY: usize = 5;

#[derive(Default)]
struct Bucket {
    items: Vec<Value>,
    truncated: bool,
}

fn failure(message: String) -> Failure {
    let text = message.to_lowercase();
    let has = |needles: &[&str]| needles.iter().any(|needle| text.contains(needle));
    let kind = if has(&["404", "not found"]) {
        ErrorKind::NotFound
    } else if has(&["401", "403", "forbidden", "unauthorized"]) {
        ErrorKind::Forbidden
    } else {
        ErrorKind::Unknown
    };
    Failure::new(kind, message)
}

impl TeaRead<'_> {
    fn bucket(&self, login: &str, path: &str) -> Result<Bucket, String> {
        let mut items = Vec::new();
        for page in 1..=MAX_PAGES {
            let query = format!("{path}?page={page}&limit={PAGE_SIZE}");
            let found: Vec<Value> = self.api(login, &query)?;
            let last = found.len() < PAGE_SIZE;
            items.extend(found);
            if last {
                return Ok(Bucket {
                    items,
                    truncated: false,
                });
            }
        }
        Ok(Bucket {
            items,
            truncated: true,
        })
    }
}

impl Tea<'_> {
    pub(in crate::services::git) fn timeline(
        &self,
        host: &str,
        request: &PullRequestTimelineRequest,
        number: u64,
    ) -> Result<Timeline, Failure> {
        let remote =
            super::super::snapshot::GitCli::new(self.cwd).stdout(&["remote", "get-url", "origin"]);
        let (login, _) = self
            .login_with_remote(host, remote.as_deref())
            .map_err(|state| Failure {
                auth: Some(state),
                ..Failure::new(ErrorKind::Forbidden, "Gitea login unavailable")
            })?;
        let read = TeaRead {
            tea: self,
            status_origin: None,
        };
        let repo = repo_path(&request.repo_owner, &request.repo_name);
        let pull: Value = read
            .api(&login, &format!("{repo}/pulls/{number}"))
            .map_err(failure)?;
        let comments = read.bucket(&login, &format!("{repo}/issues/{number}/comments"));
        let reviews_path = format!("{repo}/pulls/{number}/reviews");
        let (comments, reviews) = match (comments, read.bucket(&login, &reviews_path)) {
            (Err(error), Err(_)) => return Err(failure(error)),
            (comments, reviews) => (comments.unwrap_or_default(), reviews.unwrap_or_default()),
        };
        let commented: Vec<_> = reviews
            .items
            .iter()
            .filter(|review| review["comments_count"].as_u64().unwrap_or(0) > 0)
            .filter_map(|review| review["id"].as_u64())
            .collect();
        let mut inline = Bucket::default();
        for ids in commented.chunks(CONCURRENCY) {
            let found: Vec<_> = std::thread::scope(|scope| {
                let running: Vec<_> = ids
                    .iter()
                    .map(|id| {
                        let path = format!("{reviews_path}/{id}/comments");
                        let (read, login) = (&read, &login);
                        scope.spawn(move || read.bucket(login, &path))
                    })
                    .collect();
                running.into_iter().map(|reader| reader.join()).collect()
            });
            for bucket in found.into_iter().flatten().flatten() {
                inline.items.extend(bucket.items);
                inline.truncated |= bucket.truncated;
            }
        }
        let url = pull["html_url"].as_str().unwrap_or_default();
        let mut items: Vec<_> = comments
            .items
            .iter()
            .filter_map(|value| comment(value, url))
            .chain(reviews.items.iter().filter_map(review))
            .chain(inline.items.iter().filter_map(review_comment))
            .collect();
        sort(&mut items);
        Ok(Timeline {
            items,
            truncated: comments.truncated || reviews.truncated || inline.truncated,
        })
    }
}

fn text(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn item(node: &Value, times: [&str; 2]) -> Option<PullRequestTimelineItem> {
    let user = &node["user"];
    let nullable =
        |value: &Value| text(value).map_or(OptionalNullable::Null, OptionalNullable::Value);
    Some(PullRequestTimelineItem {
        id: node["id"].as_u64()?.to_string(),
        author: text(&user["login"])
            .or_else(|| text(&user["full_name"]))
            .unwrap_or_else(|| "unknown".to_owned()),
        author_url: nullable(&user["html_url"]),
        avatar_url: nullable(&user["avatar_url"]),
        body: text(&node["body"]).unwrap_or_default(),
        created_at: parse_time(times.iter().find_map(|key| node[*key].as_str())),
        url: text(&node["html_url"]).unwrap_or_default(),
        ..Default::default()
    })
}

fn comment(node: &Value, pull_url: &str) -> Option<PullRequestTimelineItem> {
    // Anything else records what happened to the pull request.
    if node["type"].as_str().is_some_and(|kind| kind != "comment") {
        return None;
    }
    let mut item = item(node, ["created_at", "created_at"])?;
    if item.url.is_empty() {
        item.url = format!("{pull_url}#issuecomment-{}", item.id);
    }
    Some(item)
}

fn review(node: &Value) -> Option<PullRequestTimelineItem> {
    let state = node["state"].as_str()?.trim().to_uppercase();
    Some(PullRequestTimelineItem {
        kind: Kind::Review,
        review_state: Some(match state.as_str() {
            "APPROVED" | "APPROVE" => ReviewState::Approved,
            "REQUEST_CHANGES" | "REQUESTED_CHANGES" | "CHANGES_REQUESTED" => {
                ReviewState::ChangesRequested
            }
            _ => ReviewState::Commented,
        }),
        ..item(node, ["submitted_at", "updated_at"])?
    })
}

fn review_comment(node: &Value) -> Option<PullRequestTimelineItem> {
    let item = item(node, ["created_at", "updated_at"])?;
    // The side a comment is not on is zero.
    let line = |key: &str| node[key].as_u64().filter(|line| *line > 0);
    let position = line("position");
    let location = text(&node["path"])
        .filter(|path| !path.is_empty())
        .map(|path| {
            // The API names no thread: comments at one place in the diff belong together.
            let anchor = position
                .or_else(|| line("original_position"))
                .map_or_else(|| format!("comment-{}", item.id), |at| format!("pos-{at}"));
            PullRequestTimelineLocation {
                line: position,
                start_line: None,
                thread_id: Some(format!("{path}#{anchor}")),
                // Older servers leave the field out.
                is_resolved: node.get("resolver").map(|resolver| !resolver.is_null()),
                is_outdated: None,
                path,
            }
        });
    Some(PullRequestTimelineItem {
        review_id: node["pull_request_review_id"]
            .as_u64()
            .map(|id| id.to_string()),
        location,
        ..item
    })
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{fs, os::unix::fs::PermissionsExt};

    fn read(script: &str) -> Result<Timeline, Failure> {
        let dir = tempfile::tempdir().unwrap();
        let program = dir.path().join("tea");
        let script = format!(
            r#"#!/bin/sh
case "$*" in
  "login list -o json") printf '[{{"name":"alice","url":"https://forge.example"}}]\n';;
{script}
  *) printf 'HTTP/1.1 404 Not Found\r\n\r\n{{}}';;
esac
"#
        );
        fs::write(&program, script).unwrap();
        fs::set_permissions(&program, fs::Permissions::from_mode(0o700)).unwrap();
        let request = serde_json::from_value(json!({
            "cwd":dir.path(),"prNumber":7,"repoOwner":"o","repoName":"r","requestId":"req",
        }))
        .unwrap();
        Tea {
            program: &program,
            cwd: dir.path(),
        }
        .timeline("forge.example", &request, 7)
    }

    const PULL: &str = r#"  "api --login alice -i repos/o/r/pulls/7") printf '{"html_url":"https://forge.example/o/r/pulls/7"}\n';;"#;

    #[test]
    fn timeline_merges_comments_reviews_and_inline_comments() {
        let timeline = read(&format!(
            r#"{PULL}
  *"issues/7/comments?page=1&limit=50") cat <<'JSON'
[{{"id":1,"body":"hi","user":{{"login":"bob","avatar_url":"https://a"}},"created_at":"2026-01-01T00:00:01Z"}},
 {{"id":2,"type":"label","body":"","created_at":"2026-01-01T00:00:02Z"}}]
JSON
;;
  *"pulls/7/reviews?page=1&limit=50") cat <<'JSON'
[{{"id":3,"state":"REQUEST_CHANGES","body":"no","comments_count":2,"submitted_at":"2026-01-01T00:00:03Z","html_url":"https://r"}}]
JSON
;;
  *"pulls/7/reviews/3/comments?page=1&limit=50") cat <<'JSON'
[{{"id":4,"body":"new","path":"a.rs","position":12,"original_position":0,"resolver":null,"pull_request_review_id":3,"created_at":"2026-01-01T00:00:04Z"}},
 {{"id":5,"body":"old","path":"a.rs","position":0,"original_position":9,"resolver":{{"login":"bob"}},"created_at":"2026-01-01T00:00:05Z"}}]
JSON
;;"#
        ))
        .unwrap();
        assert!(!timeline.truncated);
        let ids: Vec<_> = timeline.items.iter().map(|item| item.id.as_str()).collect();
        assert_eq!(ids, ["1", "3", "4", "5"]);
        let [first, review, new, old] = timeline.items.as_slice() else {
            unreachable!()
        };
        assert_eq!(first.author, "bob");
        assert_eq!(
            first.url,
            "https://forge.example/o/r/pulls/7#issuecomment-1"
        );
        assert_eq!(review.review_state, Some(ReviewState::ChangesRequested));
        assert_eq!(new.review_id.as_deref(), Some("3"));
        let location = new.location.as_ref().unwrap();
        assert_eq!(location.line, Some(12));
        assert_eq!(location.thread_id.as_deref(), Some("a.rs#pos-12"));
        assert_eq!(location.is_resolved, Some(false));
        let location = old.location.as_ref().unwrap();
        assert_eq!((location.line, location.is_resolved), (None, Some(true)));
        assert_eq!(location.thread_id.as_deref(), Some("a.rs#pos-9"));
    }

    #[test]
    fn one_unreadable_part_does_not_hide_the_rest() {
        let comments = r#"  *"issues/7/comments?page=1&limit=50") printf '[{"id":1}]';;"#;
        let timeline = read(&format!("{PULL}\n{comments}")).unwrap();
        assert_eq!(timeline.items.len(), 1);
        for script in [PULL, ""] {
            assert_eq!(read(script).unwrap_err().error.kind, ErrorKind::NotFound);
        }
    }
}
