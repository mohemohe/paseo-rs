use super::*;
use crate::composer::AttachmentKind;
use crate::state::{ConnectionStatus, ServerInfoView};
use serde_json::json;
use std::sync::mpsc::{Receiver, channel};

fn items() -> Vec<Item> {
    serde_json::from_value(json!([
        {"id":"C0","kind":"comment","author":"bot","body":" ","createdAt":0,"url":""},
        {"id":"R1","kind":"review","author":"ann","body":"","reviewState":"changes_requested","createdAt":60_000,"url":"https://example.org/r1"},
        {"id":"C1","kind":"comment","author":"bo","body":"Looks **good**","createdAt":120_000,"url":"https://example.org/c1"},
        {"id":"C2","kind":"comment","author":"ann","body":"Fix this","createdAt":180_000,"url":"https://example.org/c2","reviewId":"R1",
         "location":{"path":"src/lib.rs","line":9,"startLine":7,"threadId":"T1","isResolved":false,"isOutdated":false}},
        {"id":"C3","kind":"comment","author":"bo","body":"Done","createdAt":240_000,"url":"https://example.org/c3","reviewId":"R9",
         "location":{"path":"src/lib.rs","line":9,"startLine":7,"threadId":"T1","isResolved":false,"isOutdated":false}},
        {"id":"C4","kind":"comment","author":"bo","body":"Old","createdAt":300_000,"url":"https://example.org/c4","threadId":"T2","threadIsResolved":true}
    ]))
    .unwrap()
}

fn fixture() -> (State, Receiver<BridgeCommand>) {
    let status = serde_json::from_value(json!({
        "url":"https://github.com/org/repo/pull/12","title":"Add the tab","state":"open",
        "headRefName":"feature","baseRefName":"main","isDraft":false,"isMerged":false,
        "repoOwner":"org","repoName":"repo","mergeable":"MERGEABLE","checksStatus":"failure",
        "checks":[
            {"name":"build","status":"success","url":"https://example.org/build"},
            {"name":"lint","status":"failure","url":"https://example.org/lint","checkRunId":7,"workflowRunId":9}
        ]
    }))
    .unwrap();
    let mut state = State::default();
    let (commands, received) = channel();
    state.live_mode = true;
    state.bridge_commands = Some(commands);
    state.connection = ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    state.server_info = Some(ServerInfoView {
        features: ["forgeCheckDetails".into()].into(),
        ..Default::default()
    });
    let id = state.selected_workspace.clone();
    let workspace = state.workspaces.iter_mut().find(|ws| ws.id == id).unwrap();
    workspace.pull_request = crate::bridge_sidebar::checkout_pr_hint(&status);
    state.explorer_open = true;
    state.select_explorer_tab(ExplorerTab::PullRequest);
    (state, received)
}

fn reads(received: &Receiver<BridgeCommand>) -> Vec<(PullRequestRead, u64)> {
    received
        .try_iter()
        .filter_map(|command| match command {
            BridgeCommand::ExplorerPullRequest {
                read, generation, ..
            } => Some((read, generation)),
            _ => None,
        })
        .collect()
}

fn answer(state: &mut State, generation: u64, result: Result<ExplorerReply, String>) {
    let workspace = state.selected_workspace.clone();
    state.apply_explorer(&workspace, "", generation, result);
}

fn timeline() -> ExplorerReply {
    let mut timeline: PullRequestTimelineResponse = serde_json::from_value(json!({})).unwrap();
    timeline.items = items();
    ExplorerReply::Timeline(Some(Box::new(timeline)))
}

fn attached(state: &State) -> Vec<(String, String)> {
    let key = state.selected_composer_key().unwrap();
    let attachments = state.compose.attachments.get(&key);
    attachments
        .into_iter()
        .flatten()
        .map(|attachment| {
            let AttachmentKind::Restored { value, .. } = &attachment.kind else {
                panic!("expected text")
            };
            let paseo_protocol::AgentAttachment::Text { text, .. } = value.as_ref() else {
                panic!("expected text")
            };
            (attachment.name.clone(), text.clone())
        })
        .collect()
}

#[test]
fn threads_nest_under_the_review_they_came_with() {
    let items = items();
    let entries = entries(&items);
    let ids: Vec<_> = entries.iter().map(Entry::id).collect();
    assert_eq!(ids, ["R1", "C1", "thread:T2"]);
    let Entry::Review(_, threads) = &entries[0] else {
        panic!("expected a review with threads")
    };
    assert_eq!(threads[0].comments.len(), 2);
    assert_eq!(
        path_and_lines(threads[0].location.unwrap()),
        "src/lib.rs:7-9"
    );
    assert!(!entries[0].settled() && entries[2].settled());
}

#[test]
fn ages_count_whole_units() {
    const MINUTE: i64 = 60_000;
    for (minutes, expected) in [
        (0, "just now"),
        (59, "59m ago"),
        (60, "1h ago"),
        (24 * 60, "1d ago"),
        (30 * 24 * 60, "1mo ago"),
        (365 * 24 * 60, "1y ago"),
    ] {
        assert_eq!(age(Lang::En, 0, minutes * MINUTE), expected);
    }
}

#[test]
fn timeline_loads_once_until_the_pull_request_or_the_user_asks_again() {
    let (mut state, received) = fixture();
    let [(PullRequestRead::Timeline { number: 12, .. }, first)] = reads(&received)[..] else {
        panic!("expected one timeline request")
    };
    state.sync_changes();
    assert_eq!(reads(&received), []);
    answer(&mut state, first, Ok(timeline()));
    assert!(!state.pull_request_pane().unwrap().loading());

    let id = state.selected_workspace.clone();
    let workspace = state.workspaces.iter_mut().find(|ws| ws.id == id).unwrap();
    let pull_request = workspace.pull_request.as_mut().unwrap();
    pull_request.details.checks.clear();
    state.sync_changes();
    assert_eq!(reads(&received), []);
    let workspace = state.workspaces.iter_mut().find(|ws| ws.id == id).unwrap();
    let pull_request = workspace.pull_request.as_mut().unwrap();
    pull_request.details.review = Some(crate::sidebar_model::PrReview::Approved);
    state.sync_changes();
    assert_eq!(reads(&received).len(), 1);
    state.refresh_pull_request();
    let (_, last) = reads(&received).remove(0);
    answer(&mut state, last, Err("offline".into()));
    let timeline = &state.pull_request_pane().unwrap().timeline;
    assert_eq!(timeline, &Some(Err("offline".into())));
}

#[test]
fn activity_unfolds_and_goes_to_the_chat() {
    let (mut state, received) = fixture();
    let (_, request) = reads(&received).remove(0);
    answer(&mut state, request, Ok(timeline()));
    let mut rt = rune::Runtime::new(state, crate::view, (1280., 1600.), rune::Env::new(true, 1.));
    rt.frame(0.);
    assert!(rt.find("pr-activity-body-C1").is_some());
    assert!(rt.find("pr-activity-body-C4").is_none());
    rt.click("pr-activity-toggle-thread:T2");
    rt.click("pr-activity-toggle-C1");
    rt.frame(0.1);
    assert!(rt.find("pr-activity-body-C4").is_some());
    assert!(rt.find("pr-activity-body-C1").is_none());

    rt.click("pr-pane-add-all");
    let names: Vec<_> = attached(&rt.state)
        .into_iter()
        .map(|(name, _)| name)
        .collect();
    // The resolved discussion stays out.
    assert_eq!(names, ["ann", "bo", "src/lib.rs:7-9"]);
    rt.click("pr-activity-add-thread:T1");
    let attached = attached(&rt.state);
    assert_eq!(attached.len(), 3);
    let text = &attached[2].1;
    assert!(text.starts_with("GitHub pull request review thread\nPull request: #12 Add the tab\n"));
    assert!(text.contains("Thread state: unresolved"));
    assert!(text.contains("Fix this\n\n---\n\nbo ("));
    rt.click("pr-activity-add-C3");
    let attached = self::attached(&rt.state);
    assert_eq!(attached.len(), 4);
    assert!(attached[3].1.contains("Location: src/lib.rs:7-9\n\nDone"));
}

#[test]
fn a_failed_check_is_attached_with_its_log_when_there_is_one() {
    let (state, received) = fixture();
    let mut rt = rune::Runtime::new(state, crate::view, (1280., 800.), rune::Env::new(true, 1.));
    rt.frame(0.);
    reads(&received);
    assert!(rt.find("pr-pane-check-add-Success-0").is_none());
    rt.click("pr-pane-check-add-Failure-0");
    rt.click("pr-pane-check-add-Failure-0");
    let requests = reads(&received);
    let [
        (
            PullRequestRead::Check {
                check_run_id: Some(7),
                ..
            },
            first,
        ),
    ] = requests[..]
    else {
        panic!("expected one request: {requests:?}")
    };
    let details = serde_json::from_value(json!({
        "checkRunId":7,"name":"lint","conclusion":"failure","detailsUrl":"https://example.org/details",
        "annotations":[{"path":"a.rs","startLine":4,"annotationLevel":"failure","message":"bad"}],
        "failedJobs":[{"jobId":1,"name":"lint","conclusion":"failure","logTail":"one\ntwo"}]
    }))
    .unwrap();
    answer(&mut rt.state, first, Ok(ExplorerReply::Check(details)));
    let (name, text) = attached(&rt.state).remove(0);
    assert_eq!(name, "lint");
    for part in [
        "Conclusion: failure",
        "- a.rs:4 failure: bad",
        "- lint: failure\n  ```\n  one\n  two\n  ```",
    ] {
        assert!(text.contains(part), "{text}");
    }

    // A forge that cannot answer still leaves the check itself, in place of the first.
    rt.frame(0.1);
    rt.click("pr-pane-check-add-Failure-0");
    let (_, second) = reads(&received).remove(0);
    answer(&mut rt.state, second, Err("gone".into()));
    let attached = attached(&rt.state);
    assert_eq!(attached.len(), 1);
    assert!(!attached[0].1.contains("Conclusion"));

    rt.click("pr-pane-check-group-Failure");
    rt.frame(0.2);
    assert!(rt.find("pr-pane-check-Failure-0").is_none());
}
