//! Review comments written on the working diff. They are kept per comparison, travel with the
//! composer as an attachment, and can be sent straight to an open agent as feedback.
use std::collections::BTreeMap;

use paseo_protocol::checkout::{DiffHunk, DiffLineType, ParsedDiffFile};
use paseo_protocol::{
    AgentAttachment, CheckoutDiffMode, OptionalNullable, RequiredNullable, ReviewAttachmentComment,
    ReviewAttachmentContext, ReviewAttachmentContextLine, ReviewAttachmentContextLineType,
    ReviewCommentSide, ReviewMime, ReviewMode,
};
use serde::{Deserialize, Serialize};

use crate::bridge::BridgeCommand;
use crate::composer::{self, AttachmentKind, ComposerAttachment, OutgoingMessage, SendBehavior};
use crate::i18n::{tr, trf};
use crate::state::{State, WorkspaceTabSlot};

/// Marks the composer attachment built from the comments under the draft key that follows.
pub(crate) const SOURCE_PREFIX: &str = "paseo-review:";
const CONTEXT_RADIUS: usize = 3;

/// Upstream `ReviewDraftComment`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Comment {
    pub(crate) id: String,
    pub(crate) file_path: String,
    pub(crate) side: ReviewCommentSide,
    pub(crate) line_number: u64,
    pub(crate) body: String,
    created_at: String,
    updated_at: String,
}

/// The diff line a comment belongs to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Target {
    pub(crate) file_path: String,
    pub(crate) side: ReviewCommentSide,
    pub(crate) line_number: u64,
}

#[derive(Debug)]
pub(crate) struct Editor {
    pub(crate) target: Target,
    pub(crate) comment_id: Option<String>,
    pub(crate) input: rune::TextEdit,
}

#[derive(Debug)]
struct Sending {
    send_id: u64,
    draft_key: String,
    agent_id: String,
    attachment: AgentAttachment,
}

pub(crate) type Drafts = BTreeMap<String, Vec<Comment>>;

#[derive(Debug, Default)]
pub(crate) struct Reviews {
    pub(crate) drafts: Drafts,
    /// The comment being written on each draft key's diff.
    editors: BTreeMap<String, Editor>,
    /// Takes edits that arrive after the editor closed.
    idle: rune::TextEdit,
    /// The attachment the user took out of a workspace's composer, by workspace id. A review
    /// that differs from it is attached again.
    suppressed: BTreeMap<String, AgentAttachment>,
    /// Whether the menu of agents to send to is open.
    pub(crate) choosing: bool,
    sending: Option<Sending>,
    /// The draft whose last feedback was not sent.
    failed: Option<String>,
}

/// What the feedback button shows.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Feedback {
    /// Comments that still match a line of the diff.
    pub(crate) count: usize,
    pub(crate) sending: bool,
    pub(crate) can_send: bool,
    /// Why nothing can be sent, or that sending failed (a Japanese catalogue key).
    pub(crate) notice: Option<&'static str>,
    /// The agents whose tabs are open in the workspace: `(id, title)`.
    pub(crate) recipients: Vec<(String, String)>,
}

pub(crate) fn hunk_header(hunk: &DiffHunk) -> String {
    hunk.lines
        .first()
        .filter(|line| line.r#type == DiffLineType::Header)
        .map(|line| line.content.clone())
        .unwrap_or_else(|| {
            format!(
                "@@ -{},{} +{},{} @@",
                hunk.old_start, hunk.old_count, hunk.new_start, hunk.new_count
            )
        })
}

fn context_lines(hunk: &DiffHunk) -> Vec<ReviewAttachmentContextLine> {
    let mut old = hunk.old_start as u64;
    let mut new = hunk.new_start as u64;
    let next = |number: &mut u64| {
        let current = *number;
        *number += 1;
        RequiredNullable::value(current)
    };
    hunk.lines
        .iter()
        .filter_map(|line| {
            let (old_line_number, new_line_number, kind) = match line.r#type {
                DiffLineType::Header => return None,
                DiffLineType::Add => (
                    RequiredNullable::null(),
                    next(&mut new),
                    ReviewAttachmentContextLineType::Add,
                ),
                DiffLineType::Remove => (
                    next(&mut old),
                    RequiredNullable::null(),
                    ReviewAttachmentContextLineType::Remove,
                ),
                DiffLineType::Context => (
                    next(&mut old),
                    next(&mut new),
                    ReviewAttachmentContextLineType::Context,
                ),
            };
            Some(ReviewAttachmentContextLine {
                old_line_number,
                new_line_number,
                kind,
                content: line.content.clone(),
            })
        })
        .collect()
}

/// Upstream `buildReviewAttachmentSnapshot`: comments whose line left the diff are skipped.
fn snapshot(
    comments: &[Comment],
    files: &[ParsedDiffFile],
    cwd: &str,
    mode: CheckoutDiffMode,
    base_ref: Option<&str>,
) -> Option<AgentAttachment> {
    let comments: Vec<_> = comments
        .iter()
        .filter_map(|comment| {
            let file = files.iter().find(|file| file.path == comment.file_path)?;
            file.hunks.iter().find_map(|hunk| {
                let lines = context_lines(hunk);
                let index = lines.iter().position(|line| {
                    let number = match comment.side {
                        ReviewCommentSide::Old => &line.old_line_number,
                        ReviewCommentSide::New => &line.new_line_number,
                    };
                    number.as_option() == Some(&comment.line_number)
                })?;
                let end = lines.len().min(index + CONTEXT_RADIUS + 1);
                Some(ReviewAttachmentComment {
                    file_path: comment.file_path.clone(),
                    side: comment.side,
                    line_number: comment.line_number,
                    body: comment.body.clone(),
                    context: ReviewAttachmentContext {
                        hunk_header: hunk_header(hunk),
                        target_line: lines[index].clone(),
                        lines: lines[index.saturating_sub(CONTEXT_RADIUS)..end].to_vec(),
                    },
                })
            })
        })
        .collect();
    (!comments.is_empty()).then(|| AgentAttachment::Review {
        mime_type: ReviewMime,
        cwd: cwd.to_owned(),
        mode: match mode {
            CheckoutDiffMode::Uncommitted => ReviewMode::Uncommitted,
            CheckoutDiffMode::Base => ReviewMode::Base,
            CheckoutDiffMode::All => ReviewMode::All,
        },
        base_ref: base_ref.map_or(OptionalNullable::Null, |base| {
            OptionalNullable::Value(base.to_owned())
        }),
        comments,
    })
}

/// Whether two reviews hold the same comments, whatever the code around them now is.
fn same_comments(a: &AgentAttachment, b: &AgentAttachment) -> bool {
    let (
        AgentAttachment::Review {
            mode: a_mode,
            comments: a,
            ..
        },
        AgentAttachment::Review {
            mode: b_mode,
            comments: b,
            ..
        },
    ) = (a, b)
    else {
        return false;
    };
    let same = |(a, b): (&ReviewAttachmentComment, &ReviewAttachmentComment)| {
        (&a.file_path, a.side, a.line_number, &a.body)
            == (&b.file_path, b.side, b.line_number, &b.body)
    };
    a_mode == b_mode && a.len() == b.len() && a.iter().zip(b).all(same)
}

fn review_source(attachment: &ComposerAttachment) -> Option<(&str, &AgentAttachment)> {
    let AttachmentKind::Restored {
        value,
        source_id: Some(source),
        ..
    } = &attachment.kind
    else {
        return None;
    };
    Some((source.strip_prefix(SOURCE_PREFIX)?, value))
}

/// Forgets the comments an accepted message carried, unless they were edited since.
pub(crate) fn sent(state: &mut State, workspace_id: &str, attachments: &[ComposerAttachment]) {
    let sent: Vec<_> = attachments
        .iter()
        .filter_map(review_source)
        .map(|(key, value)| (key.to_owned(), value.clone()))
        .collect();
    for (key, value) in sent {
        state.clear_sent_review(&key, &value);
    }
    send_settled(state, workspace_id);
}

/// A send from `workspace_id` ended either way: an attachment taken out for it comes back for
/// the next one.
pub(crate) fn send_settled(state: &mut State, workspace_id: &str) {
    state.reviews.suppressed.remove(workspace_id);
    state.sync_review();
}

/// The user took attachment `attachment` out of the composer.
pub(crate) fn removed(state: &mut State, attachment: &ComposerAttachment) {
    if let Some((_, review)) = review_source(attachment) {
        let workspace_id = state.selected_workspace.clone();
        state
            .reviews
            .suppressed
            .insert(workspace_id, review.clone());
    }
}

/// Handles the end of send `send_id` when it was feedback.
pub(crate) fn feedback_finished(state: &mut State, send_id: u64, accepted: bool) -> bool {
    let Some(sending) = state
        .reviews
        .sending
        .take_if(|sending| sending.send_id == send_id)
    else {
        return false;
    };
    if accepted {
        state.clear_sent_review(&sending.draft_key, &sending.attachment);
        let title = state
            .workspaces
            .iter()
            .flat_map(|workspace| &workspace.agents)
            .find(|agent| agent.id == sending.agent_id)
            .map(|agent| agent.title.clone())
            .unwrap_or_default();
        let message = trf(
            state.settings.lang(),
            "{0} にフィードバックを送信しました",
            &[&title],
        );
        crate::sidebar_archive::toast(state, message);
    } else {
        state.reviews.failed = Some(sending.draft_key);
    }
    true
}

impl State {
    /// Upstream `buildReviewDraftKey`: each comparison of a workspace has its own comments.
    fn review_key(&self) -> Option<String> {
        self.review_key_for(self.diff_base_ref().unwrap_or_default())
    }

    fn review_key_for(&self, base: &str) -> Option<String> {
        self.selected_workspace()?;
        let server = self.server_info.as_ref().map_or("", |s| &s.server_id);
        let mode = match self.diff_comparison() {
            CheckoutDiffMode::Uncommitted => "uncommitted",
            CheckoutDiffMode::Base => "base",
            CheckoutDiffMode::All => "all",
        };
        Some(format!(
            "review:server={server}:workspace={}:mode={mode}:base={base}:ignoreWhitespace={}",
            self.selected_workspace,
            self.prefs.hides_whitespace()
        ))
    }

    /// Moves what was written before the base branch was known under that branch.
    fn adopt_baseless_review(&mut self) {
        let (Some(old), Some(key)) = (self.review_key_for(""), self.review_key()) else {
            return;
        };
        if old == key {
            return;
        }
        if let Some(editor) = self.reviews.editors.remove(&old) {
            self.reviews.editors.entry(key.clone()).or_insert(editor);
        }
        if let Some(comments) = self.reviews.drafts.remove(&old) {
            self.reviews.drafts.entry(key).or_default().extend(comments);
            self.prefs.save_review_drafts(&self.reviews.drafts);
        }
    }

    /// The comments on the diff shown now.
    pub(crate) fn review_comments(&self) -> &[Comment] {
        self.review_key()
            .and_then(|key| self.reviews.drafts.get(&key))
            .map_or(&[], Vec::as_slice)
    }

    pub(crate) fn review_editor(&self) -> Option<&Editor> {
        self.reviews.editors.get(&self.review_key()?)
    }

    pub(crate) fn review_input(&mut self) -> &mut rune::TextEdit {
        let key = self.review_key().unwrap_or_default();
        let Reviews { editors, idle, .. } = &mut self.reviews;
        editors.get_mut(&key).map_or(idle, |e| &mut e.input)
    }

    pub(crate) fn start_review_comment(&mut self, target: Target) {
        if let Some(draft_key) = self.review_key() {
            let editor = Editor {
                target,
                comment_id: None,
                input: Default::default(),
            };
            self.reviews.editors.insert(draft_key, editor);
        }
    }

    pub(crate) fn edit_review_comment(&mut self, id: &str) {
        let Some(comment) = self.review_comments().iter().find(|c| c.id == id).cloned() else {
            return;
        };
        self.start_review_comment(Target {
            file_path: comment.file_path,
            side: comment.side,
            line_number: comment.line_number,
        });
        if let Some(key) = self.review_key()
            && let Some(editor) = self.reviews.editors.get_mut(&key)
        {
            editor.comment_id = Some(comment.id);
            editor.input = rune::TextEdit::new(&comment.body);
        }
    }

    pub(crate) fn cancel_review_comment(&mut self) {
        if let Some(key) = self.review_key() {
            self.reviews.editors.remove(&key);
        }
    }

    pub(crate) fn save_review_comment(&mut self) {
        let Some(key) = self.review_key() else {
            return;
        };
        let empty = |editor: &Editor| editor.input.text.trim().is_empty();
        if self.reviews.editors.get(&key).is_none_or(empty) {
            return;
        }
        let Some(editor) = self.reviews.editors.remove(&key) else {
            return;
        };
        let body = editor.input.text.trim().to_owned();
        let now = crate::locale_time::iso8601_now();
        let comments = self.reviews.drafts.entry(key).or_default();
        // Sending may have removed the original while its edit was open.
        match comments
            .iter_mut()
            .find(|comment| Some(&comment.id) == editor.comment_id.as_ref())
        {
            Some(comment) => {
                comment.body = body;
                comment.updated_at = now;
            }
            None => comments.push(Comment {
                id: composer::client_message_id(),
                file_path: editor.target.file_path,
                side: editor.target.side,
                line_number: editor.target.line_number,
                body,
                created_at: now.clone(),
                updated_at: now,
            }),
        }
        self.reviews_changed();
    }

    pub(crate) fn delete_review_comment(&mut self, id: &str) {
        let Some(key) = self.review_key() else {
            return;
        };
        if let Some(comments) = self.reviews.drafts.get_mut(&key) {
            comments.retain(|comment| comment.id != id);
        }
        self.reviews
            .editors
            .retain(|_, editor| editor.comment_id.as_deref() != Some(id));
        self.reviews_changed();
    }

    fn clear_sent_review(&mut self, key: &str, attachment: &AgentAttachment) {
        let AgentAttachment::Review { comments: sent, .. } = attachment else {
            return;
        };
        if let Some(comments) = self.reviews.drafts.get_mut(key) {
            comments.retain(|comment| {
                !sent.iter().any(|sent| {
                    sent.file_path == comment.file_path
                        && sent.side == comment.side
                        && sent.line_number == comment.line_number
                        && sent.body == comment.body
                })
            });
        }
        self.reviews_changed();
    }

    fn reviews_changed(&mut self) {
        self.reviews.failed = None;
        self.reviews
            .drafts
            .retain(|_, comments| !comments.is_empty());
        self.prefs.save_review_drafts(&self.reviews.drafts);
        self.sync_review();
    }

    fn review_attachment(&self) -> Option<AgentAttachment> {
        let comments = self.review_comments();
        if comments.is_empty() {
            return None;
        }
        let Some(Ok(files)) = &self.explorer_model()?.changes else {
            return None;
        };
        let cwd = &self.selected_workspace()?.path;
        snapshot(
            comments,
            files,
            cwd,
            self.diff_comparison(),
            self.diff_base_ref(),
        )
    }

    /// Keeps the selected workspace's composers carrying its comments (upstream
    /// `usePublishWorkingDiffAttachment`).
    pub(crate) fn sync_review(&mut self) {
        self.adopt_baseless_review();
        let Some(key) = self.review_key() else {
            return;
        };
        let mut attachment = self.review_attachment();
        if let Some(removed) = self.reviews.suppressed.get(&self.selected_workspace) {
            if attachment
                .as_ref()
                .is_some_and(|a| same_comments(a, removed))
            {
                attachment = None;
            } else {
                self.reviews.suppressed.remove(&self.selected_workspace);
            }
        }
        let source = format!("{SOURCE_PREFIX}{key}");
        composer::sync_review_attachment(self, &source, attachment);
    }

    pub(crate) fn review_feedback(&self) -> Option<Feedback> {
        if self.review_comments().is_empty() {
            return None;
        }
        let key = self.review_key()?;
        let count = match self.review_attachment() {
            Some(AgentAttachment::Review { comments, .. }) => comments.len(),
            _ => 0,
        };
        let workspace = self.selected_workspace()?;
        let recipients: Vec<_> = self
            .selected_workspace_layout()
            .into_iter()
            .flat_map(|layout| layout.panes())
            .flat_map(|(pane, _)| &pane.slots)
            .filter_map(|slot| match slot {
                WorkspaceTabSlot::Agent(id) => {
                    let agent = workspace.agents.iter().find(|agent| agent.id == *id)?;
                    Some((id.clone(), agent.title.clone()))
                }
                _ => None,
            })
            .collect();
        let sending = self
            .reviews
            .sending
            .as_ref()
            .is_some_and(|sending| sending.draft_key == key);
        let unavailable = if recipients.is_empty() {
            Some(
                "フィードバックを送信するには、このワークスペースでエージェントタブを開いてください。",
            )
        } else if !self.is_connected() {
            Some("フィードバックを送信するにはホストに接続してください。")
        } else if count == 0 {
            Some("保存したコメントはこの差分と一致しなくなりました。")
        } else {
            None
        };
        Some(Feedback {
            count,
            sending,
            can_send: unavailable.is_none() && self.reviews.sending.is_none(),
            notice: unavailable.or_else(|| {
                (self.reviews.failed.as_ref() == Some(&key))
                    .then_some("フィードバックを送信できませんでした。もう一度お試しください。")
            }),
            recipients,
        })
    }

    /// Sends at once to the only open agent, or asks which one.
    pub(crate) fn press_review_feedback(&mut self) {
        let Some(feedback) = self.review_feedback().filter(|f| f.can_send) else {
            return;
        };
        match feedback.recipients.as_slice() {
            [(agent_id, _)] => self.send_review_feedback(&agent_id.clone()),
            _ => self.reviews.choosing = true,
        }
    }

    pub(crate) fn send_review_feedback(&mut self, agent_id: &str) {
        self.reviews.choosing = false;
        let can_send = self
            .review_feedback()
            .is_some_and(|f| f.can_send && f.recipients.iter().any(|(id, _)| id == agent_id));
        let (true, Some(draft_key), Some(attachment)) =
            (can_send, self.review_key(), self.review_attachment())
        else {
            return;
        };
        let send_id = self.compose.next_send_id();
        let behavior = match self.settings.send_behavior {
            crate::preferences::SendBehavior::Steer => SendBehavior::Steer,
            _ => SendBehavior::Interrupt,
        };
        let message = OutgoingMessage {
            send_id: Some(send_id),
            dispatch: Default::default(),
            message_id: composer::client_message_id(),
            agent_id: agent_id.to_owned(),
            text: tr(
                self.settings.lang(),
                "このコードレビューに対応してください。",
            )
            .to_owned(),
            behavior,
            images: Vec::new(),
            switch: None,
            attachments: vec![attachment.clone()],
        };
        self.reviews.failed = None;
        let sent = self.bridge_commands.as_ref().is_some_and(|commands| {
            commands
                .send(BridgeCommand::SendMessage(Box::new(message)))
                .is_ok()
        });
        if sent {
            self.reviews.sending = Some(Sending {
                send_id,
                draft_key,
                agent_id: agent_id.to_owned(),
                attachment,
            });
        } else {
            self.reviews.failed = Some(draft_key);
        }
    }
}

#[cfg(test)]
#[path = "review_tests.rs"]
mod tests;
