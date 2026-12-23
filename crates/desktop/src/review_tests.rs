use super::*;
use std::sync::mpsc::{Receiver, channel};

use crate::state::{ActiveTab, ConnectionStatus, ServerInfoView, WorkspaceTab};
use rune::{Key, KeyEvent, Mods};

type Runtime = rune::Runtime<State>;

fn runtime() -> (Runtime, Receiver<BridgeCommand>) {
    let (tx, rx) = channel();
    let mut state = State::default();
    crate::scenes::working_diff_scene(&mut state);
    state.live_mode = true;
    state.connection = ConnectionStatus::Connected {
        endpoint: "test".into(),
    };
    state.server_info = Some(ServerInfoView::default());
    state.bridge_commands = Some(tx);
    let env = rune::Env::new(true, 1.);
    let mut rt = rune::Runtime::new(state, crate::view, (1280., 800.), env);
    rt.frame(0.);
    (rt, rx)
}

fn type_text(rt: &mut Runtime, text: &str) {
    rt.key(KeyEvent::from(Key::Text(text.into())));
    rt.frame(0.);
}

fn comment(rt: &mut Runtime, line: &str, body: &str) {
    rt.click(&format!("review-add-{line}"));
    rt.frame(0.);
    type_text(rt, body);
    rt.click("review-editor-save");
    rt.frame(0.);
}

/// The comment bodies attached to the selected composer.
fn attached(state: &State) -> Option<Vec<String>> {
    let key = state.selected_composer_key()?;
    let reviews: Vec<_> = state.compose.attachments.get(&key)?.iter().collect();
    let [attachment] = reviews.as_slice() else {
        panic!("expected one attachment: {reviews:?}");
    };
    let (_, AgentAttachment::Review { comments, .. }) = review_source(attachment)? else {
        return None;
    };
    Some(comments.iter().map(|c| c.body.clone()).collect())
}

fn bodies(state: &State) -> Vec<&str> {
    state
        .review_comments()
        .iter()
        .map(|comment| comment.body.as_str())
        .collect()
}

fn show_agent(rt: &mut Runtime) {
    rt.update(|state, _| {
        let workspace = state.selected_workspace.clone();
        let agent = state.selected_workspace().unwrap().agents[0].id.clone();
        crate::state::select_agent(state, &workspace, &agent);
        state.sync_composer_owner();
    });
    rt.frame(0.);
}

fn send(rt: &mut Runtime, rx: &Receiver<BridgeCommand>) -> OutgoingMessage {
    rt.update(|state, tx| {
        state.composer = rune::TextEdit::new("look");
        composer::submit(state, tx);
    });
    rt.frame(0.);
    sent_message(rx).expect("a message")
}

fn sent_message(rx: &Receiver<BridgeCommand>) -> Option<OutgoingMessage> {
    rx.try_iter().find_map(|command| match command {
        BridgeCommand::SendMessage(message) => Some(*message),
        _ => None,
    })
}

#[test]
fn snapshot_keeps_matching_lines_with_their_context() {
    let mut state = State::default();
    crate::scenes::working_diff_scene(&mut state);
    let files = state
        .explorer_model()
        .unwrap()
        .changes
        .clone()
        .unwrap()
        .unwrap();
    let comment = |side, line_number| Comment {
        id: format!("{line_number}"),
        file_path: "src/main.rs".into(),
        side,
        line_number,
        body: "why?".into(),
        created_at: String::new(),
        updated_at: String::new(),
    };
    let old = ReviewCommentSide::Old;
    let mode = CheckoutDiffMode::Uncommitted;
    let value = snapshot(
        &[comment(old, 25), comment(old, 900)],
        &files,
        "/repo",
        mode,
        Some("origin/main"),
    );
    let context = |old: Option<u64>, new: Option<u64>, kind: &str, content: &str| serde_json::json!({"oldLineNumber":old,"newLineNumber":new,"type":kind,"content":content});
    let target = context(Some(25), None, "remove", "    serve(3000);");
    assert_eq!(
        serde_json::to_value(value).unwrap(),
        serde_json::json!({
            "type":"review",
            "mimeType":"application/paseo-review",
            "cwd":"/repo",
            "mode":"uncommitted",
            "baseRef":"origin/main",
            "comments":[{
                "filePath":"src/main.rs","side":"old","lineNumber":25,"body":"why?",
                "context":{
                    "hunkHeader":"@@ -24,3 +24,3 @@",
                    "targetLine":target,
                    "lines":[
                        context(Some(24), Some(24), "context", "fn main() {"),
                        target,
                        context(None, Some(25), "add", "    serve(PORT);"),
                        context(Some(26), Some(26), "context", "}"),
                    ],
                },
            }],
        })
    );
    assert_eq!(
        snapshot(&[comment(old, 900)], &files, "/repo", mode, None),
        None
    );
}

#[test]
fn comments_are_written_edited_and_deleted_on_diff_lines() {
    let (mut rt, _rx) = runtime();
    rt.click("review-add-New-25-src/main.rs");
    rt.frame(0.);
    rt.update(|state, _| state.save_review_comment());
    assert!(
        rt.state.review_editor().is_some(),
        "an empty comment stays open"
    );
    type_text(&mut rt, "rename");
    rt.key(KeyEvent {
        key: Key::Enter,
        mods: Mods {
            cmd: true,
            ..Default::default()
        },
    });
    rt.frame(0.);
    assert!(rt.state.review_editor().is_none());
    assert_eq!(bodies(&rt.state), ["rename"]);
    let comment = rt.state.review_comments()[0].clone();
    assert_eq!(comment.side, ReviewCommentSide::New);
    assert_eq!(comment.line_number, 25);
    assert_eq!(rt.state.prefs.review_drafts(), rt.state.reviews.drafts);

    rt.click(&format!("review-comment-edit-{}", comment.id));
    rt.frame(0.);
    type_text(&mut rt, "!");
    rt.click("review-editor-save");
    rt.frame(0.);
    assert_eq!(rt.state.review_comments().len(), 1);
    assert!(rt.state.review_comments()[0].body.contains('!'));

    rt.click("review-add-Old-25-src/main.rs");
    rt.frame(0.);
    rt.key(Key::Escape.into());
    rt.frame(0.);
    assert!(rt.state.review_editor().is_none());

    rt.click(&format!("review-comment-delete-{}", comment.id));
    rt.frame(0.);
    assert!(rt.state.review_comments().is_empty());
    assert!(rt.state.prefs.review_drafts().is_empty());
}

#[test]
fn split_diff_puts_a_comment_under_its_side() {
    let (mut rt, _rx) = runtime();
    rt.update(|state, _| state.prefs.toggle_diff_layout());
    rt.frame(0.);
    comment(&mut rt, "Old-25-src/main.rs", "left");
    comment(&mut rt, "New-25-src/main.rs", "right");
    let x = |rt: &Runtime, body: &str| {
        let comments = rt.state.review_comments();
        let id = &comments.iter().find(|c| c.body == body).unwrap().id;
        rt.find(&format!("review-comment-{id}")).unwrap().0
    };
    assert!(x(&rt, "left") < x(&rt, "right"));
}

#[test]
fn comments_travel_with_the_next_message() {
    let (mut rt, rx) = runtime();
    comment(&mut rt, "New-25-src/main.rs", "first");
    show_agent(&mut rt);
    assert_eq!(attached(&rt.state).unwrap(), ["first"]);

    // Taking the pill out keeps the comment but stops attaching it.
    let key = rt.state.selected_composer_key().unwrap();
    let id = rt.state.compose.attachments[&key][0].id;
    rt.update(|state, _| composer::remove_attachment(state, id));
    show_agent(&mut rt);
    assert_eq!(attached(&rt.state), None);
    assert_eq!(bodies(&rt.state), ["first"]);
    let message = send(&mut rt, &rx);
    assert!(message.attachments.is_empty());
    let send_id = message.send_id.unwrap();
    rt.update(|state, _| composer::message_send_finished(state, send_id, true));
    rt.frame(0.);
    assert_eq!(attached(&rt.state).unwrap(), ["first"]);

    // Pressing the pill goes back to the diff.
    let id = rt.state.compose.attachments[&key][0].id;
    rt.click(&format!("composer-attachment-{id}"));
    rt.frame(0.);
    let diff = ActiveTab::Other(WorkspaceTab::WorkingDiff);
    assert_eq!(rt.state.active_tab, diff);
    show_agent(&mut rt);

    let message = send(&mut rt, &rx);
    assert_eq!(message.attachments.len(), 1);
    assert_eq!(attached(&rt.state), None);
    let send_id = message.send_id.unwrap();
    rt.update(|state, _| composer::message_send_finished(state, send_id, false));
    rt.frame(0.);
    assert_eq!(attached(&rt.state).unwrap(), ["first"]);

    let message = send(&mut rt, &rx);
    // A comment written meanwhile was not sent and stays.
    rt.update(|state, _| {
        state.start_review_comment(Target {
            file_path: "src/main.rs".into(),
            side: ReviewCommentSide::New,
            line_number: 24,
        });
        *state.review_input() = rune::TextEdit::new("second");
        state.save_review_comment();
    });
    assert_eq!(attached(&rt.state), None);
    let send_id = message.send_id.unwrap();
    rt.update(|state, _| composer::message_send_finished(state, send_id, true));
    rt.frame(0.);
    assert_eq!(bodies(&rt.state), ["second"]);
    assert_eq!(attached(&rt.state).unwrap(), ["second"]);
}

#[test]
fn each_workspace_keeps_its_open_editor_and_removed_attachment() {
    let mut state = State::default();
    crate::scenes::working_diff_scene(&mut state);
    let here = state.selected_workspace.clone();
    let other = state
        .workspaces
        .iter()
        .find(|workspace| workspace.id != here)
        .unwrap()
        .id
        .clone();
    let target = Target {
        file_path: "src/main.rs".into(),
        side: ReviewCommentSide::New,
        line_number: 24,
    };
    state.start_review_comment(target.clone());
    *state.review_input() = rune::TextEdit::new("unsaved");
    let removed = AgentAttachment::Review {
        mime_type: ReviewMime,
        cwd: String::new(),
        mode: ReviewMode::Uncommitted,
        base_ref: OptionalNullable::Null,
        comments: Vec::new(),
    };
    state.reviews.suppressed.insert(here.clone(), removed);

    state.selected_workspace = other.clone();
    assert!(state.review_editor().is_none());
    state.start_review_comment(target);
    send_settled(&mut state, &other);

    state.selected_workspace = here.clone();
    assert_eq!(state.review_editor().unwrap().input.text, "unsaved");
    assert!(state.reviews.suppressed.contains_key(&here));
}

#[test]
fn a_changed_review_returns_and_a_changed_comparison_drops_it() {
    let (mut rt, _rx) = runtime();
    comment(&mut rt, "New-25-src/main.rs", "first");
    let key = rt.state.selected_composer_key().unwrap();
    let id = rt.state.compose.attachments[&key][0].id;
    rt.update(|state, _| composer::remove_attachment(state, id));
    rt.frame(0.);
    // The code around the comment changing is no reason to attach it again.
    rt.update(|state, _| {
        let Some(Ok(files)) = &mut state.explorer_model_mut().changes else {
            panic!("changes");
        };
        let line = files[1].hunks[1].lines.last_mut().unwrap();
        line.content.push(' ');
        state.sync_review();
    });
    assert_eq!(rt.state.compose.attachments.get(&key), None);
    comment(&mut rt, "New-24-src/main.rs", "second");
    assert_eq!(attached(&rt.state).unwrap(), ["first", "second"]);
    rt.update(|state, _| {
        state.select_diff_comparison(CheckoutDiffMode::Base);
        state.sync_composer_owner();
    });
    assert_eq!(rt.state.compose.attachments.get(&key), None);
}

#[test]
fn each_base_branch_has_its_own_comments() {
    let (mut rt, rx) = runtime();
    rt.update(|state, _| {
        let server = state.server_info.as_mut().unwrap();
        server.features.insert("diffSubscription".into());
        state.select_diff_comparison(CheckoutDiffMode::Base);
    });
    let rebase = |rt: &mut Runtime, base: &str| {
        rt.update(|state, _| {
            let id = state.selected_workspace.clone();
            let ws = state.workspaces.iter_mut().find(|ws| ws.id == id).unwrap();
            ws.git.get_or_insert_default().comparison_base_ref =
                OptionalNullable::Value(base.into());
            state.sync_composer_owner();
        });
    };
    let requested = || {
        rx.try_iter()
            .filter_map(|command| match command {
                BridgeCommand::ExplorerChanges { base_ref, .. } => Some(base_ref),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(requested(), [None]);
    // What was written before the base branch was known moves under it.
    let baseless = rt.state.review_key().unwrap();
    rt.state.start_review_comment(Target {
        file_path: "src/main.rs".into(),
        side: ReviewCommentSide::New,
        line_number: 24,
    });
    rt.state.review_input().text = "early".into();
    rt.state.save_review_comment();
    rebase(&mut rt, "origin/main");
    assert_eq!(requested(), [Some("origin/main".into())]);
    assert_eq!(bodies(&rt.state), ["early"]);
    assert!(!rt.state.reviews.drafts.contains_key(&baseless));
    rebase(&mut rt, "origin/main");
    assert!(requested().is_empty());

    let key = rt.state.review_key().unwrap();
    rt.state.start_review_comment(Target {
        file_path: "src/main.rs".into(),
        side: ReviewCommentSide::New,
        line_number: 25,
    });
    rt.state.review_input().text = "why?".into();
    rt.state.save_review_comment();
    assert_eq!(bodies(&rt.state), ["early", "why?"]);
    rebase(&mut rt, "origin/next");
    assert_eq!(requested(), [Some("origin/next".into())]);
    assert_eq!(rt.state.explorer_model().unwrap().changes, None);
    assert!(bodies(&rt.state).is_empty());
    assert_ne!(rt.state.review_key().unwrap(), key);
    // A diff nobody looks at is dropped with its base branch too.
    rt.update(|state, _| {
        state.explorer_model_mut().changes = Some(Ok(vec![]));
        state.page = crate::state::Page::History;
    });
    rebase(&mut rt, "origin/main");
    assert_eq!(rt.state.explorer_model().unwrap().changes, None);
    assert_eq!(bodies(&rt.state), ["early", "why?"]);
    rt.update(|state, _| state.page = crate::state::Page::Workspace);

    // A checkout without a base says so instead of asking for a diff.
    rx.try_iter().for_each(drop);
    rt.update(|state, _| {
        let id = state.selected_workspace.clone();
        let ws = state.workspaces.iter_mut().find(|ws| ws.id == id).unwrap();
        ws.git.get_or_insert_default().comparison_base_ref = OptionalNullable::Null;
        state.sync_composer_owner();
        state.sync_composer_owner();
    });
    let commands: Vec<_> = rx.try_iter().collect();
    assert!(
        matches!(
            commands.as_slice(),
            [BridgeCommand::ExplorerChangesUnsubscribe { .. }]
        ),
        "{commands:?}"
    );
    let changes = |state: &State| state.explorer_model().unwrap().changes.clone();
    assert!(matches!(changes(&rt.state), Some(Err(_))));
    rt.update(|state, _| state.select_diff_comparison(CheckoutDiffMode::Uncommitted));
    assert_eq!(requested(), [None]);
}

#[test]
fn the_new_workspace_form_gets_no_comments() {
    let (mut rt, _rx) = runtime();
    comment(&mut rt, "New-25-src/main.rs", "first");
    rt.update(|state, _| {
        crate::state::open_workspace_tab(state, WorkspaceTab::NewWorkspace { id: 900 });
        state.sync_composer_owner();
        state.sync_review();
    });
    let key = rt.state.selected_composer_key().unwrap();
    assert!(key.is_draft());
    assert!(!rt.state.compose.attachments.contains_key(&key));
}

#[test]
fn feedback_goes_to_an_open_agent() {
    let (mut rt, rx) = runtime();
    assert!(rt.find("review-feedback").is_none());
    comment(&mut rt, "New-25-src/main.rs", "first");
    let feedback = rt.state.review_feedback().unwrap();
    assert_eq!((feedback.count, feedback.notice), (1, None));
    assert!(feedback.can_send);
    let recipients = feedback.recipients.clone();
    rt.click("review-feedback");
    rt.frame(0.);
    if recipients.len() > 1 {
        assert!(rt.state.reviews.choosing);
        rt.click(&format!("review-feedback-{}", recipients[0].0));
        rt.frame(0.);
    }
    let message = sent_message(&rx).expect("feedback");
    assert_eq!(message.agent_id, recipients[0].0);
    assert_eq!(message.text, "このコードレビューに対応してください。");
    assert_eq!(message.attachments.len(), 1);
    assert!(rt.state.review_feedback().unwrap().sending);

    let send_id = message.send_id.unwrap();
    rt.update(|state, _| composer::message_send_finished(state, send_id, false));
    rt.frame(0.);
    let feedback = rt.state.review_feedback().unwrap();
    assert!(feedback.can_send && feedback.notice.is_some());

    rt.update(|state, _| state.send_review_feedback(&recipients[0].0));
    let send_id = sent_message(&rx).unwrap().send_id.unwrap();
    rt.update(|state, _| composer::message_send_finished(state, send_id, true));
    rt.frame(0.);
    assert!(rt.state.review_comments().is_empty());
    assert!(rt.find("review-feedback").is_none());
    assert_eq!(
        rt.state.active_tab,
        ActiveTab::Other(WorkspaceTab::WorkingDiff)
    );
}

#[test]
fn feedback_explains_why_it_cannot_be_sent() {
    let (mut rt, _rx) = runtime();
    comment(&mut rt, "New-25-src/main.rs", "first");
    rt.update(|state, _| state.explorer_model_mut().changes = Some(Ok(Vec::new())));
    let feedback = rt.state.review_feedback().unwrap();
    assert!(!feedback.can_send && feedback.count == 0);
    assert_eq!(
        feedback.notice,
        Some("保存したコメントはこの差分と一致しなくなりました。")
    );
    rt.update(|state, _| {
        state.connection = ConnectionStatus::Disconnected {
            reason: String::new(),
        }
    });
    assert_eq!(
        rt.state.review_feedback().unwrap().notice,
        Some("フィードバックを送信するにはホストに接続してください。")
    );
}
