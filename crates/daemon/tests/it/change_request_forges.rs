#![cfg(unix)]

use crate::paseo_tools::Fixture;
use paseo_daemon::{
    DaemonIntegrations, DaemonLaunchOptions, integrations::ChangeRequestWatchTiming,
};
use serde_json::{Value, json};
use std::{fs, os::unix::fs::PermissionsExt, path::Path};
use tokio::time::{Duration, sleep, timeout};

const GLAB: &str = r#"#!/bin/sh
[ "$1" = api ] || exit 1
for endpoint in "$@"; do :; done
case "${endpoint%%\?*}" in
    projects/org%2Fteam%2Frepo/merge_requests/7)
        state=opened
        if [ -f "$0.merged" ]; then state=merged; fi
        printf '{"iid":7,"state":"%s","web_url":"https://gitlab.com/org/team/repo/-/merge_requests/7","sha":"abc","head_pipeline":{"id":42,"status":"success"}}\n' "$state" ;;
    projects/org%2Fteam%2Frepo/merge_requests/8)
        state=opened
        if [ -f "$0.merged" ]; then state=merged; fi
        printf '{"iid":8,"state":"%s","web_url":"https://gitlab.com/org/team/repo/-/merge_requests/8","sha":"abc","head_pipeline":{"id":43,"project_id":99,"status":"failed","web_url":"https://gitlab.com/fork/repo/-/pipelines/43"}}\n' "$state" ;;
    projects/99/pipelines/43/jobs)
        printf 'HTTP/1.1 403 Forbidden\r\n\r\n{"message":"Forbidden"}\n'
        exit 1 ;;
    projects/org%2Fteam%2Frepo/pipelines/42/jobs)
        echo '[{"id":9,"name":"build","status":"success"}]' ;;
    */discussions)
        if [ -f "$0.history" ]; then
            echo '[{"notes":[{"id":3,"system":true,"body":"approved this merge request","author":{"username":"sam"}}]}]'
        else
            echo '[]'
        fi ;;
    */approvals) echo called >> "$0.calls"; echo '{"approved_by":[]}' ;;
    *) exit 1 ;;
esac
"#;

const TEA: &str = r#"#!/bin/sh
if [ "$1 $2" = "login list" ]; then
    echo '[{"name":"wrong","url":"https://codeberg.org/sub"},{"name":"work","url":"https://codeberg.org"}]'
    exit 0
fi
[ "$1 $2 $3 $4" = "api --login work -i" ] || exit 1
case "${5%%\?*}" in
    repos/owner/repo/pulls/7)
        state=open
        merged=false
        if [ -f "$0.merged" ]; then state=closed; merged=true; fi
        printf '{"number":7,"state":"%s","merged":%s,"head":{"sha":"abc"},"html_url":"https://codeberg.org/owner/repo/pulls/7"}\n' "$state" "$merged" ;;
    repos/owner/repo/commits/abc/status)
        echo '{"state":"success","statuses":[{"id":9,"context":"build","status":"success"}]}' ;;
    repos/owner/repo/actions/tasks) echo '{"workflow_runs":[],"total_count":0}' ;;
    repos/owner/repo/issues/7/comments|repos/owner/repo/pulls/7/reviews) echo '[]' ;;
    *) exit 1 ;;
esac
"#;

fn fake_forges(
    home: &Path,
    integrations: &mut DaemonIntegrations,
    options: &mut DaemonLaunchOptions,
) {
    options.change_request_watch_timing = Some(ChangeRequestWatchTiming {
        initial_delay: Duration::from_millis(5),
        poll_interval: Duration::from_millis(60),
        digest_window: Duration::from_millis(50),
        retry_delay: Duration::from_millis(100),
    });
    integrations.gh_program = home.join("missing-gh");
    integrations.glab_program = home.join("glab");
    integrations.tea_program = home.join("tea");
    for (program, script) in [
        (&integrations.glab_program, GLAB),
        (&integrations.tea_program, TEA),
    ] {
        fs::write(program, script).unwrap();
        fs::set_permissions(program, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

async fn watch(input: &str, url: &str, check_id: &str, marker: &str) {
    let mut f = Fixture::with_launch(None, fake_forges).await;
    let result = f
        .call_tool(
            &f.id.clone(),
            "subscribe_change_request",
            json!({"url":input}),
        )
        .await;
    assert_eq!(result["isError"], false, "{result}");
    assert_eq!(
        result["structuredContent"],
        json!({
            "url":url, "state":"open", "subscribed":true, "stale":false,
            "headSha":"abc", "reviewDecision":null, "checksState":"passed",
            "checks":[{"id":check_id,"name":"build","state":"passed"}]
        })
    );

    assert_merge_update(f.restart().await, url, marker).await;
}

async fn assert_merge_update(f: Fixture, url: &str, marker: &str) {
    fs::write(f.home.path().join(marker), "").unwrap();
    let expected = format!("Paseo change request update for {url}\nChange request merged.");
    timeout(Duration::from_secs(10), async {
        loop {
            if f.caller_stdin()
                .lines()
                .filter_map(|line| serde_json::from_str::<Value>(line).ok())
                .any(|frame| {
                    frame["message"]["content"][0]["text"]
                        .as_str()
                        .is_some_and(|text| text.starts_with(&expected))
                })
            {
                return;
            }
            sleep(Duration::from_millis(30)).await;
        }
    })
    .await
    .expect("restored watch delivered merge update");
    f.shutdown().await;
}

#[tokio::test]
async fn gitlab_restricted_fork_jobs_preserve_pipeline_and_merge_update() {
    let url = "https://gitlab.com/org/team/repo/-/merge_requests/8";
    let mut f = Fixture::with_launch(None, fake_forges).await;
    let result = f
        .call_tool(
            &f.id.clone(),
            "subscribe_change_request",
            json!({"url":url}),
        )
        .await;
    assert_eq!(result["isError"], false, "{result}");
    let snapshot = &result["structuredContent"];
    assert_eq!(snapshot["subscribed"], true);
    assert_eq!(snapshot["checksState"], "failed");
    assert_eq!(
        snapshot["checks"],
        json!([{
            "id":"pipeline:43", "name":"Pipeline #43", "state":"failed",
            "url":"https://gitlab.com/fork/repo/-/pipelines/43"
        }])
    );
    assert_merge_update(f, url, "glab.merged").await;
}

#[tokio::test]
async fn gitlab_merge_request() {
    watch(
        "https://gitlab.com/org/team/repo/-/merge_requests/7#note_1",
        "https://gitlab.com/org/team/repo/-/merge_requests/7",
        "job:9",
        "glab.merged",
    )
    .await;
}

#[tokio::test]
async fn codeberg_pull_request() {
    watch(
        "https://codeberg.org/Owner/Repo/pulls/7",
        "https://codeberg.org/owner/repo/pulls/7",
        "status:9",
        "tea.merged",
    )
    .await;
}

#[tokio::test]
async fn gitlab_registration_skips_historical_approval_counts() {
    let mut f = Fixture::with_launch(None, fake_forges).await;
    fs::write(f.home.path().join("glab.history"), "").unwrap();
    let result = f
        .call_tool(
            &f.id.clone(),
            "subscribe_change_request",
            json!({"url":"https://gitlab.com/org/team/repo/-/merge_requests/7"}),
        )
        .await;
    assert_eq!(result["isError"], false, "{result}");
    assert!(!f.home.path().join("glab.calls").exists());
}
