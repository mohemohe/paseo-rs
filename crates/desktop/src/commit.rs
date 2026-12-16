//! Commit dialog. Keep only the file summaries on the UI thread, never the diff hunks.
use paseo_protocol::checkout::ParsedDiffFile;
use rune::{El, ScrollSpec, TextEdit, col, row, text};
use rune_kit::{Checkbox, CheckboxColors, Dialog, Kit, TextArea};

use crate::bridge::BridgeCommand;
use crate::i18n::{Lang, tr, trf};
use crate::sidebar_actions::{dispatch_git, git_pending, send};
use crate::state::{GitAction, GitRequest, MockOutgoingAction, State};
use crate::theme::{Theme, type_scale};
use crate::view::action_button;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct File {
    pub path: String,
    pub old_path: Option<String>,
    pub marker: char,
    pub additions: u64,
    pub deletions: u64,
    pub selected: bool,
}

impl From<&ParsedDiffFile> for File {
    fn from(file: &ParsedDiffFile) -> Self {
        Self {
            path: file.path.clone(),
            old_path: file.old_path.clone().filter(|old| old != &file.path),
            marker: if file.is_new {
                'A'
            } else if file.is_deleted {
                'D'
            } else if file.old_path.as_ref().is_some_and(|old| old != &file.path) {
                'R'
            } else {
                'M'
            },
            additions: file.additions as u64,
            deletions: file.deletions as u64,
            selected: true,
        }
    }
}

pub(crate) struct DialogState {
    pub(crate) workspace_id: String,
    cwd: String,
    branch: Option<String>,
    request_id: String,
    pub(crate) submit_error: Option<String>,
    diff: Option<Result<Vec<File>, String>>,
}

pub(crate) fn open(state: &mut State) {
    let Some(workspace) = state.selected_workspace() else {
        return;
    };
    let cwd = workspace.path.clone();
    let request_id = if state.live_mode {
        paseo_client::new_request_id()
    } else {
        format!("mock-diff-{}", state.outgoing_actions.len())
    };
    state.commit_dialog = Some(DialogState {
        workspace_id: workspace.id.clone(),
        cwd: cwd.clone(),
        branch: workspace.branch.clone(),
        request_id: request_id.clone(),
        diff: None,
        submit_error: None,
    });
    if state.live_mode {
        if !state.is_connected()
            || !send(
                state,
                BridgeCommand::CommitDiff {
                    cwd,
                    request_id: request_id.clone(),
                },
            )
        {
            receive(
                state,
                &request_id,
                Err(tr(state.settings.lang(), "ホストに接続できません").into()),
            );
        }
    } else {
        state
            .outgoing_actions
            .push(MockOutgoingAction::CommitDiffRequested { cwd, request_id });
    }
}

pub(crate) fn receive(state: &mut State, request_id: &str, result: Result<Vec<File>, String>) {
    // Cancel and reopen can leave two reads in flight for the very same checkout.
    if let Some(dialog) = &mut state.commit_dialog
        && dialog.request_id == request_id
        && dialog.diff.is_none()
    {
        dialog.diff = Some(result);
    }
}

pub(crate) fn close(state: &mut State) {
    state.commit_dialog = None;
    state.commit_message = TextEdit::new("");
}

fn ready(state: &State, dialog: &DialogState) -> bool {
    !git_pending(state, &dialog.workspace_id)
        && state.selected_workspace().is_some_and(|workspace| {
            workspace.id == dialog.workspace_id
                && workspace.path == dialog.cwd
                && workspace.branch == dialog.branch
                && workspace.git.is_some()
        })
}

fn submit(state: &mut State) {
    let Some(dialog) = &state.commit_dialog else {
        return;
    };
    let Some(Ok(files)) = &dialog.diff else {
        return;
    };
    if !ready(state, dialog) || !files.iter().any(|file| file.selected) {
        return;
    }
    let message = state.commit_message.text.trim();
    let paths = state.host_supports("checkoutCommitPaths").then(|| {
        files
            .iter()
            .filter(|f| f.selected)
            .flat_map(|f| f.old_path.iter().chain(std::iter::once(&f.path)).cloned())
            .collect()
    });
    let request = GitRequest::Commit {
        message: (!message.is_empty()).then(|| message.to_owned()),
        paths,
    };
    let workspace_id = dialog.workspace_id.clone();
    let cwd = dialog.cwd.clone();
    if let Some(dialog) = &mut state.commit_dialog {
        dialog.submit_error = None;
    }
    dispatch_git(state, workspace_id, cwd, request);
}

fn checkbox(
    kit: &Kit,
    index: Option<usize>,
    label: &str,
    checked: bool,
    mixed: bool,
    pending: bool,
) -> El {
    Checkbox::new(checked)
        .indeterminate(mixed)
        .disabled(pending)
        .label(label)
        .hide_label()
        .on_toggle(move |state: &mut State| {
            let Some(Ok(files)) = state.commit_dialog.as_mut().and_then(|d| d.diff.as_mut()) else {
                return;
            };
            if let Some(index) = index {
                if let Some(file) = files.get_mut(index) {
                    file.selected = !file.selected;
                }
            } else {
                for file in files {
                    file.selected = !checked;
                }
            }
        })
        .build(kit)
        .key(index.map_or_else(
            || "commit-select-all".into(),
            |i| format!("commit-file-{i}"),
        ))
}

fn file_list(
    lang: Lang,
    files: &[File],
    selected: usize,
    selectable: bool,
    pending: bool,
    t: &Theme,
    kit: &Kit,
) -> El {
    // The default weak checkbox border blends into the dark dialog surface.
    let mut checks = kit.clone();
    checks.c.border_weak = t.foreground_extra_muted;
    checks.metrics.checkbox = Some(CheckboxColors {
        fill: t.accent,
        border: t.accent,
        mark: t.accent_foreground,
    });
    let mut heading = row()
        .w_full()
        .center_y()
        .gap(8.0)
        .px(10.0)
        .h(34.0)
        .fill(t.surface2);
    if selectable {
        heading.push_child(checkbox(
            &checks,
            None,
            tr(lang, "すべて選択"),
            selected == files.len(),
            selected > 0 && selected < files.len(),
            pending,
        ));
    }
    heading.push_child(
        text(tr(lang, "変更ファイル"))
            .font(type_scale::sm_medium())
            .color(t.foreground)
            .grow(1.0),
    );
    heading.push_child(
        text(trf(
            lang,
            "{0} / {1} 件",
            &[&selected.to_string(), &files.len().to_string()],
        ))
        .font(type_scale::sm())
        .color(t.foreground_muted),
    );
    let height = 32.0_f32.max(type_scale::base().line_height + 8.0);
    let mut list = col()
        .key("commit-file-list")
        .fill(t.surface1)
        .w_full()
        .h(height * files.len().min(6) as f32)
        .scroll(ScrollSpec::default());
    for (index, file) in files.iter().enumerate() {
        let color = match file.marker {
            'A' => t.diff_addition,
            'D' => t.diff_deletion,
            'R' => t.status_merged,
            _ => t.status_warning,
        };
        let mut line = row()
            .w_full()
            .center_y()
            .gap(8.0)
            .h(height)
            .px(10.0)
            .hover_fill(t.surface2);
        if selectable {
            line.push_child(checkbox(
                &checks,
                Some(index),
                &file.path,
                file.selected,
                false,
                pending,
            ));
        }
        list.push_child(
            line.child(
                text(file.marker.to_string())
                    .font(type_scale::sm_medium())
                    .color(color)
                    .w(14.0),
            )
            .child(
                text(file.path.clone())
                    .font(type_scale::base())
                    .color(t.foreground)
                    .grow(1.0)
                    .shrink()
                    .min_w(0.0)
                    .truncate()
                    .help(file.path.clone()),
            )
            .child(
                text(format!("+{}", file.additions))
                    .font(type_scale::sm())
                    .color(t.diff_addition),
            )
            .child(
                text(format!("−{}", file.deletions))
                    .font(type_scale::sm())
                    .color(t.diff_deletion),
            ),
        );
    }
    col()
        .w_full()
        .radius(8.0)
        .clip_rounded(8.0)
        .border(1.0, t.border_accent)
        .child(heading)
        .child(list)
}

pub(crate) fn overlay(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    let Some(dialog) = &state.commit_dialog else {
        return;
    };
    let lang = state.settings.lang();
    let pending = git_pending(state, &dialog.workspace_id);
    let selectable = state.host_supports("checkoutCommitPaths");
    let mut body = col().w_full().padding(20.0).gap(12.0).child(
        text(tr(lang, "変更をコミット"))
            .font(type_scale::xl())
            .color(t.foreground),
    );
    let mut enabled = false;
    let files = match &dialog.diff {
        None => text(tr(lang, "変更を読み込み中..."))
            .key("commit-loading")
            .font(type_scale::base())
            .color(t.foreground_muted),
        Some(Err(error)) => text(error.clone())
            .key("commit-error")
            .role("alert")
            .w_full()
            .wrap()
            .font(type_scale::base())
            .color(t.status_danger),
        Some(Ok(files)) if files.is_empty() => text(tr(lang, "コミットする変更がありません"))
            .font(type_scale::base())
            .color(t.foreground_muted),
        Some(Ok(files)) => {
            let selected = files.iter().filter(|f| f.selected).count();
            enabled = selected > 0 && ready(state, dialog);
            file_list(lang, files, selected, selectable, pending, t, kit)
        }
    };
    body.push_child(files);
    if !selectable {
        body.push_child(
            text(tr(lang, "このホストではすべての変更をコミットします。"))
                .key("commit-all-note")
                .font(type_scale::sm())
                .color(t.foreground_muted),
        );
    }
    body.push_child(
        TextArea::new(&state.commit_message)
            .width(None)
            .rows(4)
            .read_only(pending)
            .return_inserts_newline(true)
            .placeholder(tr(
                lang,
                "コミットメッセージ（空欄の場合はホストが自動生成します）",
            ))
            .label(tr(lang, "コミットメッセージ"))
            .on_edit(|state: &mut State| &mut state.commit_message)
            .build(kit)
            .key("commit-message")
            .w_full()
            .autofocus(),
    );
    if let Some(error) = &dialog.submit_error {
        body.push_child(
            text(error.clone())
                .key("commit-error")
                .role("alert")
                .w_full()
                .wrap()
                .font(type_scale::base())
                .color(t.status_danger),
        );
    }
    let cancel = if pending {
        tr(lang, "閉じる")
    } else {
        tr(lang, "キャンセル")
    };
    let submit_label = tr(
        lang,
        if pending {
            GitAction::Commit.pending_label()
        } else {
            GitAction::Commit.label()
        },
    );
    let actions = row()
        .gap(8.0)
        .child(action_button(
            "commit-cancel",
            cancel,
            cancel,
            true,
            t.surface3,
            t.foreground,
            |state, _| close(state),
        ))
        .child(action_button(
            "commit-submit",
            submit_label,
            submit_label,
            enabled,
            t.accent,
            t.accent_foreground,
            |state, _| submit(state),
        ));
    Dialog::new("commit-dialog", tr(lang, "変更をコミット"))
        .open(true)
        .width(540.0)
        .fit()
        .header(false)
        .child(body)
        .footer(actions)
        .on_close(close)
        .build(kit, layer);
}
