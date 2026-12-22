//! Sidebar, git, GitHub and usage wire types against upstream-shaped frames
//! (`tests/fixtures/protocol`, see PROVENANCE.md).

use crate::test_paths;
use paseo_protocol::*;
use serde_json::{Value, json};

fn fixture(name: &str) -> String {
    let path = test_paths::manifest_dir().join(format!("../../tests/fixtures/protocol/{name}"));
    std::fs::read_to_string(&path)
        .unwrap_or_else(|error| panic!("failed to read {}: {error}", path.display()))
}

/// JSON numbers compared by value: `f64` wire fields re-serialize `11` as `11.0`.
fn normalize_numbers(value: Value) -> Value {
    match value {
        Value::Number(number) => json!(number.as_f64().expect("finite JSON number")),
        Value::Array(items) => Value::Array(items.into_iter().map(normalize_numbers).collect()),
        Value::Object(map) => Value::Object(
            map.into_iter()
                .map(|(key, value)| (key, normalize_numbers(value)))
                .collect(),
        ),
        other => other,
    }
}

fn fixture_value(name: &str) -> Value {
    normalize_numbers(serde_json::from_str(&fixture(name)).unwrap())
}

fn inbound(name: &str) -> SessionInboundMessage {
    let expected = fixture_value(name);
    let decoded =
        decode_ws_inbound(&fixture(name)).unwrap_or_else(|error| panic!("{name}: {error}"));
    let encoded = encode_ws_inbound(&decoded).unwrap();
    assert_eq!(
        normalize_numbers(serde_json::from_str(&encoded).unwrap()),
        expected,
        "{name} roundtrip"
    );
    match decoded {
        WSInboundMessage::Session { message } => message,
        other => panic!("{name}: expected a session message, got {other:?}"),
    }
}

fn outbound(name: &str) -> SessionOutboundMessage {
    let expected = fixture_value(name);
    let decoded =
        decode_ws_outbound(&fixture(name)).unwrap_or_else(|error| panic!("{name}: {error}"));
    let encoded = encode_ws_outbound(&decoded).unwrap();
    assert_eq!(
        normalize_numbers(serde_json::from_str(&encoded).unwrap()),
        expected,
        "{name} roundtrip"
    );
    let read = read_ws_outbound(&fixture(name)).unwrap();
    assert!(read.skipped.is_empty(), "{name} skipped {:?}", read.skipped);
    match decoded {
        WSOutboundMessage::Session { message } => message,
        other => panic!("{name}: expected a session message, got {other:?}"),
    }
}

fn session_frame(message: Value) -> String {
    json!({ "type": "session", "message": message }).to_string()
}

#[test]
fn workspace_update_carries_typed_git_and_github_runtime() {
    let SessionOutboundMessage::WorkspaceUpdate { payload } =
        outbound("workspace_update_git_runtime.json")
    else {
        panic!("expected workspace_update");
    };
    let WorkspaceUpdateKind::Upsert { workspace, seq, .. } = *payload else {
        panic!("expected an upsert");
    };
    assert_eq!(seq, Some(42));
    assert_eq!(
        workspace.branch.as_value().map(String::as_str),
        Some("feature/libesim-317")
    );
    assert_eq!(
        workspace.base_branch.as_value().map(String::as_str),
        Some("main")
    );
    assert_eq!(
        workspace.updated_at.as_deref(),
        Some("2026-12-12T04:00:00.000Z")
    );
    assert_eq!(
        workspace.pinned_at.as_value().map(String::as_str),
        Some("2026-12-10T09:30:00.000Z")
    );
    let diff = workspace.diff_stat.as_value().expect("diff stat");
    assert_eq!((diff.additions, diff.deletions), (11.0, 1.0));
    let git = workspace.git_runtime.as_value().expect("git runtime");
    assert_eq!(git.is_dirty, OptionalNullable::Value(true));

    let runtime = workspace.github_runtime.as_value().expect("github runtime");
    assert_eq!(runtime.features_enabled, Some(true));
    assert!(runtime.error.is_null());
    let pr = runtime.pull_request.as_value().expect("pull request");
    assert_eq!(pr.number, Some(366));
    assert_eq!(pr.state, PullRequestState::Merged);
    assert!(pr.merged());
    assert_eq!(pr.is_draft, Some(false));
    assert_eq!(pr.mergeable, Some(PullRequestMergeable::Unknown));
    assert_eq!(pr.checks_status, Some(PullRequestChecksStatus::Success));
    assert_eq!(
        pr.review_decision,
        OptionalNullable::Value(PullRequestReviewDecision::Approved)
    );
    assert_eq!(pr.repo_owner.as_deref(), Some("org"));
    // Server-side keys beyond the schema are kept verbatim.
    assert_eq!(pr.extra.get("headSha"), Some(&json!("abc1234def5678")));
    assert_eq!(
        pr.extra.get("forgeSpecific"),
        Some(&json!({"forge": "github", "mergeStateStatus": "CLEAN"}))
    );
    let checks = pr.checks.as_ref().expect("checks");
    assert_eq!(checks.len(), 2);
    assert_eq!(checks[0].status, PullRequestCheckStatus::Success);
    assert_eq!(checks[0].duration.as_deref(), Some("3m 12s"));
    assert_eq!(checks[0].check_run_id, Some(1));
    assert_eq!(checks[0].workflow_run_id, Some(9));
    assert_eq!(checks[1].status, PullRequestCheckStatus::Skipped);
    assert!(checks[1].url.is_null());
    assert_eq!(workspace.forge.as_deref(), Some("github"));
}

#[test]
fn upstream_runtime_example_without_pull_request_decodes() {
    let SessionOutboundMessage::FetchWorkspacesResponse { payload } =
        outbound("fetch_workspaces_response_runtime_no_pr.json")
    else {
        panic!("expected fetch_workspaces_response");
    };
    let runtime = payload.entries[0]
        .github_runtime
        .as_value()
        .expect("github runtime");
    assert!(runtime.pull_request.is_null());
    assert_eq!(
        runtime.refreshed_at.as_value().map(String::as_str),
        Some("2026-04-12T00:00:00.000Z")
    );
    assert!(payload.entries[0].branch.is_missing());
}

fn descriptor_with_runtime(runtime: Value) -> Value {
    json!({
        "type": "workspace_update",
        "payload": {
            "kind": "upsert",
            "workspace": {
                "id": "ws", "projectId": "p", "projectDisplayName": "p", "projectRootPath": "/p",
                "projectKind": "git", "workspaceKind": "local_checkout", "name": "main",
                "status": "done", "activityAt": null, "githubRuntime": runtime,
            },
        },
    })
}

fn decoded_runtime(runtime: Value) -> WorkspaceGitHubRuntime {
    let message = decode_ws_outbound(&session_frame(descriptor_with_runtime(runtime)))
        .unwrap_or_else(|error| panic!("{error}"));
    let WSOutboundMessage::Session {
        message: SessionOutboundMessage::WorkspaceUpdate { payload },
    } = message
    else {
        panic!("expected workspace_update");
    };
    let WorkspaceUpdateKind::Upsert { workspace, .. } = *payload else {
        panic!("expected an upsert");
    };
    workspace
        .github_runtime
        .into_option()
        .expect("github runtime")
}

#[test]
fn github_runtime_keeps_unknown_values_and_extra_keys() {
    let runtime = json!({
        "featuresEnabled": true,
        "futureField": {"nested": true},
        "pullRequest": {
            "url": "https://github.com/o/r/pull/7", "title": "t", "state": "MERGED",
            "baseRefName": "main", "headRefName": "x", "isMerged": true,
            "mergeable": "BLOCKED",
            "checks": [{"name": "ci", "status": "neutral", "url": null, "traits": ["required"]}],
            "checksStatus": "flaky", "reviewDecision": "dismissed",
            "github": null,
            "projectPath": "/p",
        },
    });
    let decoded = decoded_runtime(runtime.clone());
    assert_eq!(
        decoded.extra.get("futureField"),
        Some(&json!({"nested": true}))
    );
    let pr = decoded.pull_request.as_value().expect("pull request");
    assert_eq!(pr.number, None);
    assert_eq!(pr.state, PullRequestState::Other("MERGED".to_owned()));
    assert!(pr.merged(), "isMerged wins over an unknown state");
    assert_eq!(pr.mergeable, Some(PullRequestMergeable::Unknown));
    let checks = pr.checks.as_ref().expect("checks");
    assert_eq!(
        checks[0].status,
        PullRequestCheckStatus::Other("neutral".to_owned())
    );
    assert_eq!(
        checks[0].traits.as_deref(),
        Some(&["required".to_owned()][..])
    );
    assert_eq!(
        pr.checks_status,
        Some(PullRequestChecksStatus::Other("flaky".to_owned()))
    );
    assert_eq!(
        pr.review_decision,
        OptionalNullable::Value(PullRequestReviewDecision::Other("dismissed".to_owned()))
    );
    assert!(pr.github.is_null());
    assert_eq!(pr.extra.get("projectPath"), Some(&json!("/p")));

    // Unknown spellings serialize back unchanged; a caught `mergeable` reads as UNKNOWN.
    let mut expected = runtime;
    expected["pullRequest"]["mergeable"] = json!("UNKNOWN");
    assert_eq!(serde_json::to_value(&decoded).unwrap(), expected);
}

#[test]
fn github_runtime_mergeable_catches_any_present_value() {
    for (value, expected) in [
        (json!("MERGEABLE"), PullRequestMergeable::Mergeable),
        (json!("CONFLICTING"), PullRequestMergeable::Conflicting),
        (json!("UNKNOWN"), PullRequestMergeable::Unknown),
        (json!(null), PullRequestMergeable::Unknown),
        (json!(3), PullRequestMergeable::Unknown),
    ] {
        let runtime = decoded_runtime(json!({
            "pullRequest": {
                "url": "u", "title": "t", "state": "open", "baseRefName": "main",
                "headRefName": "x", "isMerged": false, "mergeable": value,
            },
        }));
        let pr = runtime.pull_request.into_option().expect("pull request");
        assert_eq!(pr.mergeable, Some(expected));
    }
}

#[test]
fn github_runtime_rejects_malformed_known_fields() {
    for runtime in [
        // `url` and `title` are required.
        json!({"pullRequest": {"state": "open", "baseRefName": "m", "headRefName": "x", "isMerged": false}}),
        // `featuresEnabled` is `.optional()`, not nullable.
        json!({"featuresEnabled": null}),
        // A check's `url` is required (nullable).
        json!({"pullRequest": {"url": "u", "title": "t", "state": "open", "baseRefName": "m",
            "headRefName": "x", "isMerged": false, "checks": [{"name": "ci", "status": "success"}]}}),
    ] {
        let frame = session_frame(descriptor_with_runtime(runtime.clone()));
        assert!(
            decode_ws_outbound(&frame).is_err(),
            "{runtime} should not decode"
        );
    }
}

#[test]
fn workspace_pin_set_frames_roundtrip() {
    let message = inbound("workspace_pin_set_request.json");
    assert_eq!(request_id(&message), Some("req-pin-1"));
    assert!(matches!(
        message,
        SessionInboundMessage::WorkspacePinSet { pinned: true, .. }
    ));
    let SessionOutboundMessage::WorkspacePinSetResponse { payload } =
        outbound("workspace_pin_set_response.json")
    else {
        panic!("expected workspace.pin.set.response");
    };
    assert!(payload.accepted);
    assert!(payload.error.is_null());
}

#[test]
fn project_list_and_update_frames_roundtrip() {
    let message = inbound("project_list_request.json");
    assert_eq!(request_id(&message), Some("req-projects"));
    let SessionOutboundMessage::ProjectListResponse { payload } =
        outbound("project_list_response.json")
    else {
        panic!("expected project.list.response");
    };
    assert_eq!(payload.projects[0].project_display_name, "libesim");
    let SessionOutboundMessage::ProjectUpdate { payload } = outbound("project_update_upsert.json")
    else {
        panic!("expected project.update");
    };
    assert!(matches!(
        *payload,
        ProjectUpdatePayload::Upsert { seq: Some(8), .. }
    ));
    let SessionOutboundMessage::ProjectUpdate { payload } = outbound("project_update_remove.json")
    else {
        panic!("expected project.update");
    };
    assert!(
        matches!(*payload, ProjectUpdatePayload::Remove { ref project_id, .. } if project_id == "proj_old")
    );
}

#[test]
fn usage_list_reports_frames_roundtrip() {
    let message = inbound("usage_list_reports_request.json");
    assert_eq!(request_id(&message), Some("req-usage"));
    let SessionOutboundMessage::UsageListReportsUpdate { payload } =
        outbound("usage_list_reports_update.json")
    else {
        panic!("expected usage.list_reports.update");
    };
    let UsageEntryReport::Available(report) = &payload.report.report else {
        panic!("expected an available report");
    };
    assert_eq!(report.plan_label.as_deref(), Some("Max"));
    assert_eq!(report.windows[1].short_label.as_deref(), Some("wk"));
    assert_eq!(report.windows[1].used_pct, OptionalNullable::Value(12.25));
    assert_eq!(report.windows[1].tone, Some(UsageTone::Ok));
    assert!(report.windows[1].runs_out_at.is_null());
    assert!(report.windows[0].runs_out_at.is_missing());
    let balances = report.balances.as_ref().expect("balances");
    assert_eq!(balances[0].unit, UsageBalanceUnit::Usd);

    let SessionOutboundMessage::UsageListReportsUpdate { payload } =
        outbound("usage_list_reports_update_unavailable.json")
    else {
        panic!("expected usage.list_reports.update");
    };
    assert!(matches!(
        payload.report.report,
        UsageEntryReport::Unavailable {
            problem: UsageProblem::Expired { .. }
        }
    ));
    assert_eq!(payload.report.refresh, Some(UsageRefresh::Manual));
    let login_errors = payload.report.login_errors.as_ref().expect("login errors");
    assert!(matches!(
        login_errors[0].report,
        UsageLoginErrorReport::Error(UsageErrorReport { .. })
    ));

    let SessionOutboundMessage::UsageListReportsResponse { payload } =
        outbound("usage_list_reports_response.json")
    else {
        panic!("expected usage.list_reports.response");
    };
    assert!(payload.error.is_null());
}

#[test]
fn usage_report_changed_status_is_readable_and_constructible() {
    let SessionOutboundMessage::OtherStatus { payload } =
        outbound("status_usage_report_changed.json")
    else {
        panic!("expected a non-server_info status");
    };
    let report = payload
        .usage_report()
        .expect("usage_report_changed status")
        .expect("valid report");
    assert_eq!(report.source_id, "claude");
    let rebuilt = OtherStatusPayload::usage_report_changed(&report).unwrap();
    assert_eq!(
        normalize_numbers(rebuilt.to_value()),
        normalize_numbers(payload.to_value())
    );
    let other = OtherStatusPayload {
        status: "daemon_config_changed".to_owned(),
        fields: Default::default(),
    };
    assert!(other.usage_report().is_none());
}

#[test]
fn usage_reports_reject_unknown_report_statuses() {
    let frame = session_frame(json!({
        "type": "usage.list_reports.update",
        "payload": {
            "requestId": "r",
            "report": {
                "id": "x", "account": {}, "fetchedAt": "t", "sourceId": "s", "sourceLabel": "S",
                "report": {"status": "throttled"},
            },
        },
    }));
    assert!(decode_ws_outbound(&frame).is_err());
    assert!(matches!(
        read_ws_outbound_lenient(&frame),
        OutboundRead::Unrecognized(_)
    ));
}

#[test]
fn checkout_status_frames_roundtrip() {
    let message = inbound("checkout_status_request.json");
    assert_eq!(request_id(&message), Some("req-status"));
    let SessionOutboundMessage::CheckoutStatusResponse { payload } =
        outbound("checkout_status_response_git.json")
    else {
        panic!("expected checkout_status_response");
    };
    assert!(payload.is_git);
    assert_eq!(payload.upstream_state, Some(CheckoutUpstreamState::Tracked));
    assert_eq!(payload.ahead_of_origin, RequiredNullable::value(1.0));
    for name in [
        "checkout_status_response_not_git.json",
        "checkout_status_response_paseo_worktree.json",
    ] {
        assert!(matches!(
            outbound(name),
            SessionOutboundMessage::CheckoutStatusResponse { .. }
        ));
    }

    let SessionOutboundMessage::CheckoutStatusUpdate { payload } =
        outbound("checkout_status_update.json")
    else {
        panic!("expected checkout_status_update");
    };
    assert_eq!(payload.subscription_id.as_deref(), Some("sub_events"));
    assert_eq!(
        payload.status.request_id,
        "subscription:/Users/dev/src/libesim"
    );
    let pr_status = payload.pr_status.as_ref().expect("prStatus");
    let status = pr_status.status.as_option().expect("pr status");
    assert_eq!(status.checks_status, Some(PullRequestChecksStatus::Pending));
}

fn checkout_status_frame(payload: Value) -> String {
    session_frame(json!({"type": "checkout_status_response", "payload": payload}))
}

fn git_status(overrides: Value) -> Value {
    let mut payload = json!({
        "cwd": "/r", "error": null, "requestId": "r", "isGit": true, "isPaseoOwnedWorktree": false,
        "repoRoot": "/r", "currentBranch": "main", "isDirty": false, "baseRef": "main",
        "aheadBehind": null, "aheadOfOrigin": null, "behindOfOrigin": null, "hasRemote": false,
        "remoteUrl": null,
    });
    for (key, value) in overrides.as_object().expect("overrides object") {
        payload[key] = value.clone();
    }
    payload
}

#[test]
fn checkout_status_enforces_the_upstream_union() {
    // Non-Paseo git statuses default a missing mainRepoRoot to null.
    let decoded = decode_ws_outbound(&checkout_status_frame(git_status(json!({})))).unwrap();
    let encoded = serde_json::to_value(&decoded).unwrap();
    assert_eq!(encoded["message"]["payload"]["mainRepoRoot"], Value::Null);

    // Non-git statuses drop mainRepoRoot (zod strips it).
    let not_git = git_status(json!({
        "isGit": false, "repoRoot": null, "currentBranch": null, "isDirty": null,
        "baseRef": null, "mainRepoRoot": "/r",
    }));
    let decoded = decode_ws_outbound(&checkout_status_frame(not_git)).unwrap();
    let encoded = serde_json::to_value(&decoded).unwrap();
    assert!(encoded["message"]["payload"].get("mainRepoRoot").is_none());

    for invalid in [
        // A non-git status must not name a branch.
        git_status(json!({"isGit": false, "repoRoot": null, "isDirty": null, "baseRef": null})),
        // Git statuses require isDirty.
        git_status(json!({"isDirty": null})),
        // Paseo-owned worktrees require mainRepoRoot and baseRef.
        git_status(json!({"isPaseoOwnedWorktree": true})),
        git_status(json!({"isPaseoOwnedWorktree": true, "mainRepoRoot": "/m", "baseRef": null})),
    ] {
        assert!(
            decode_ws_outbound(&checkout_status_frame(invalid.clone())).is_err(),
            "{invalid} should not decode"
        );
    }
}

#[test]
fn checkout_pr_status_applies_upstream_defaults() {
    let message = inbound("checkout_pr_status_request.json");
    assert_eq!(request_id(&message), Some("req-pr"));
    let SessionOutboundMessage::CheckoutPrStatusResponse { payload } =
        outbound("checkout_pr_status_response.json")
    else {
        panic!("expected checkout_pr_status_response");
    };
    assert_eq!(payload.auth_state(), Some("authenticated"));
    let status = payload.status.as_option().expect("status");
    let github = status.github.as_ref().expect("github facts");
    assert!(github.repository.auto_merge_allowed);
    assert_eq!(status.checks[0].check_run_id, Some(2));

    let minimal = session_frame(json!({
        "type": "checkout_pr_status_response",
        "payload": {
            "cwd": "/r", "githubFeaturesEnabled": true, "error": null, "requestId": "r",
            "status": {
                "url": "u", "title": "t", "state": "open", "baseRefName": "main",
                "headRefName": "x", "isMerged": false, "github": {},
            },
        },
    }));
    let decoded = decode_ws_outbound(&minimal).unwrap();
    let encoded = serde_json::to_value(&decoded).unwrap();
    let payload = &encoded["message"]["payload"];
    assert_eq!(payload["forge"], json!("github"));
    assert!(payload.get("authState").is_none());
    let status = &payload["status"];
    assert_eq!(status["forge"], json!("github"));
    assert_eq!(status["isDraft"], json!(false));
    assert_eq!(status["mergeable"], json!("UNKNOWN"));
    assert_eq!(status["checks"], json!([]));
    assert_eq!(
        status["github"],
        json!({
            "mergeStateStatus": null, "autoMergeRequest": null,
            "viewerCanEnableAutoMerge": false, "viewerCanDisableAutoMerge": false,
            "viewerCanMergeAsAdmin": false, "viewerCanUpdateBranch": false,
            "repository": {
                "autoMergeAllowed": false, "mergeCommitAllowed": false,
                "squashMergeAllowed": false, "rebaseMergeAllowed": false,
                "viewerDefaultMergeMethod": null,
            },
            "isMergeQueueEnabled": false, "isInMergeQueue": false,
        })
    );
}

#[test]
fn checkout_commit_pull_push_frames_roundtrip() {
    let SessionInboundMessage::CheckoutCommit(commit) = inbound("checkout_commit_request.json")
    else {
        panic!("expected checkout_commit_request");
    };
    assert_eq!(commit.add_all, Some(true));
    assert_eq!(commit.message, None);
    for (name, id) in [
        ("checkout_pull_request.json", "req-pull"),
        ("checkout_push_request.json", "req-push"),
    ] {
        assert_eq!(request_id(&inbound(name)), Some(id));
    }
    let SessionOutboundMessage::CheckoutCommitResponse { payload } =
        outbound("checkout_commit_response_error.json")
    else {
        panic!("expected checkout_commit_response");
    };
    assert!(!payload.success);
    assert_eq!(
        payload.error.as_option().map(|error| &error.code),
        Some(&CheckoutErrorCode::Unknown)
    );
    assert!(matches!(
        outbound("checkout_pull_response.json"),
        SessionOutboundMessage::CheckoutPullResponse { .. }
    ));
    let SessionOutboundMessage::CheckoutPushResponse { payload } =
        outbound("checkout_push_response.json")
    else {
        panic!("expected checkout_push_response");
    };
    assert!(payload.success);
    assert!(payload.error.is_null());
}

#[test]
fn new_responses_correlate_with_their_requests() {
    for (name, request_id) in [
        ("workspace_pin_set_response.json", "req-pin-1"),
        ("project_list_response.json", "req-projects"),
        ("usage_list_reports_response.json", "req-usage"),
        ("checkout_status_response_git.json", "req-status"),
        ("checkout_pr_status_response.json", "req-pr"),
        ("checkout_push_response.json", "req-push"),
    ] {
        let frame: Value = serde_json::from_str(&fixture(name)).unwrap();
        let identity = correlated_response_identity(&frame).expect(name);
        assert_eq!(identity.request_id, request_id, "{name}");
    }
    // Usage updates and checkout status events are not responses.
    for name in [
        "usage_list_reports_update.json",
        "checkout_status_update.json",
    ] {
        let frame: Value = serde_json::from_str(&fixture(name)).unwrap();
        assert!(correlated_response_identity(&frame).is_none(), "{name}");
    }
}

#[test]
fn checkout_actions_roundtrip_and_correlate() {
    for (req, res) in [
        (
            "checkout_refresh_request.json",
            "checkout_refresh_response.json",
        ),
        (
            "checkout_switch_branch_request.json",
            "checkout_switch_branch_response.json",
        ),
        ("stash_save_request.json", "stash_save_response.json"),
        ("stash_pop_request.json", "stash_pop_response.json"),
        (
            "checkout_discard_changes_request.json",
            "checkout_discard_changes_response.json",
        ),
        ("stash_list_request.json", "stash_list_response.json"),
        (
            "checkout_merge_request.json",
            "checkout_merge_response.json",
        ),
        (
            "checkout_merge_from_base_request.json",
            "checkout_merge_from_base_response.json",
        ),
        (
            "workspace_base_branch_set_request.json",
            "workspace_base_branch_set_response.json",
        ),
        (
            "checkout_diff_get_request.json",
            "checkout_diff_get_response.json",
        ),
    ] {
        let message = inbound(req);
        let response = outbound(res);
        let frame: Value = serde_json::from_str(&fixture(res)).unwrap();
        let identity = correlated_response_identity(&frame).unwrap();
        assert_eq!(
            request_id(&message),
            Some(identity.request_id.as_str()),
            "{req}"
        );
        assert_eq!(
            serde_json::to_value(response).unwrap()["type"],
            identity.response_type
        );
    }
}

#[test]
fn checkout_request_options_preserve_presence_and_reject_null() {
    for message in [
        json!({"type":"checkout_commit_request","cwd":"/repo","requestId":"r","paths":[]}),
        json!({"type":"checkout_merge_request","cwd":"/repo","requestId":"r","strategy":"future"}),
        json!({"type":"stash_list_request","cwd":"/repo","requestId":"r"}),
    ] {
        let decoded = decode_ws_inbound(&session_frame(message.clone())).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap()["message"], message);
    }
    for message in [
        json!({"type":"checkout_commit_request","cwd":"/repo","requestId":"r","paths":null}),
        json!({"type":"stash_list_request","cwd":"/repo","requestId":"r","paseoOnly":null}),
        json!({"type":"stash_pop_request","cwd":"/repo","requestId":"r","stashIndex":-1}),
        json!({"type":"checkout.discard_changes.request","cwd":"/repo","requestId":"r","paths":[]}),
    ] {
        assert!(decode_ws_inbound(&session_frame(message)).is_err());
    }
}

#[test]
fn checkout_nullable_response_fields_are_required() {
    for (name, pointer, key) in [
        ("workspace_base_branch_set_response.json", "", "baseRef"),
        ("workspace_base_branch_set_response.json", "", "error"),
        ("stash_list_response.json", "/entries/0", "branch"),
        (
            "checkout_diff_get_response.json",
            "/files/0/hunks/0/lines/0/tokens/0",
            "style",
        ),
    ] {
        let mut frame: Value = serde_json::from_str(&fixture(name)).unwrap();
        let object = frame["message"]["payload"].pointer_mut(pointer).unwrap();
        object.as_object_mut().unwrap().remove(key).unwrap();
        assert!(decode_ws_outbound(&frame.to_string()).is_err(), "{key}");
    }
}
