//! Sidebar selection, worktree preflight and the lifetime of an optimistic archive.
//! The bridge owns request correlation. This module owns the batch and its undo window.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use rune::{Color, El, Tx, WakeKey, col, el, icon, row, text};
use rune_kit::{Dialog, Kit};

use paseo_protocol::WorkspaceArchiveWarning;

use crate::archive_warnings;
use crate::bridge::{WorkspaceAction, WorkspaceActionEvent};
use crate::i18n::{Lang, tr, trf};
use crate::icons;
use crate::sidebar_actions::send_workspace_action;
use crate::sidebar_model::DiffStat;
use crate::state::{State, Workspace, WorkspaceKind, WorkspaceLayout, select_workspace};
use crate::theme::{Theme, metrics, type_scale};
use crate::view::action_button;

const DISCONNECTED: &str = "ホストが接続されていません";
const UNDO_WINDOW: Duration = Duration::from_secs(6);
const CHECK_DELAY: Duration = Duration::from_millis(150);

#[derive(Debug, Default)]
struct Selection {
    ids: Vec<String>,
    anchor: Option<String>,
    // Each successive Shift click starts from here, so moving back shrinks the range.
    base: Option<Vec<String>>,
}

#[derive(Debug)]
struct Target {
    id: String,
    cwd: String,
    name: String,
    kind: WorkspaceKind,
    diff: Option<DiffStat>,
    dirty: bool,
    ahead: u64,
    /// From a host that checks archives. Older hosts leave `dirty` and `ahead` instead.
    warnings: Vec<WorkspaceArchiveWarning>,
    unsaved: Vec<String>,
}

impl Target {
    fn new(state: &State, row: &Workspace) -> Self {
        // Cached Git data is only a fixture in deterministic scenes; live decisions always
        // use the host's answer. A diff count alone never authorizes force.
        let mock_git = row
            .git
            .as_ref()
            .filter(|_| row.kind == WorkspaceKind::Worktree && !state.live_mode);
        Self {
            unsaved: state
                .files
                .iter()
                .filter(|((workspace, _), file)| workspace == &row.id && file.unsaved())
                .map(|((_, path), _)| path.clone())
                .collect(),
            id: row.id.clone(),
            name: row.name.clone(),
            cwd: row.path.clone(),
            kind: row.kind,
            diff: row.diff_stat,
            dirty: mock_git.is_some_and(|git| git.is_dirty),
            ahead: mock_git.and_then(|git| git.ahead).unwrap_or_default(),
            warnings: Vec::new(),
        }
    }

    fn reasons(&self, lang: Lang) -> Vec<String> {
        let mut reasons = self
            .warnings
            .iter()
            .map(|warning| archive_warnings::describe(lang, warning))
            .collect::<Vec<_>>();
        if self.dirty {
            let diff = self.diff.unwrap_or_default();
            let lines = archive_warnings::line_changes(lang, diff.additions, diff.deletions);
            reasons.push(if lines.is_empty() {
                tr(lang, "未コミットの変更").to_owned()
            } else {
                trf(lang, "未コミットの変更（{0}）", &[&lines])
            });
        }
        if self.ahead > 0 {
            reasons.push(if self.ahead == 1 {
                tr(lang, "1件の未プッシュコミット").to_owned()
            } else {
                trf(
                    lang,
                    "{0}件の未プッシュコミット",
                    &[&self.ahead.to_string()],
                )
            });
        }
        if let [path] = self.unsaved.as_slice() {
            reasons.push(trf(lang, "「{0}」の未保存の変更が破棄されます。", &[path]));
        } else if !self.unsaved.is_empty() {
            reasons.push(trf(
                lang,
                "{0}件のファイルの未保存の変更が破棄されます。",
                &[&self.unsaved.len().to_string()],
            ));
        }
        reasons
    }
}

#[derive(Debug)]
struct Plan {
    lang: Lang,
    prefix: String,
    targets: Vec<Target>,
    checking: BTreeSet<String>,
    error: Option<String>,
    show_spinner_at: Option<Instant>,
    /// The batch this asks about again. While its undo is offered, the archives join it.
    joins: Option<String>,
}

impl Plan {
    fn new(lang: Lang) -> Self {
        // Disconnect resets ArchiveState, but replies from the old bridge may still arrive.
        static NEXT_PLAN: AtomicU64 = AtomicU64::new(1);
        Self {
            lang,
            prefix: format!("{}:", NEXT_PLAN.fetch_add(1, Ordering::Relaxed)),
            targets: Vec::new(),
            checking: BTreeSet::new(),
            error: None,
            show_spinner_at: Some(Instant::now() + CHECK_DELAY),
            joins: None,
        }
    }

    fn preflight_key(&self, workspace_id: &str) -> String {
        format!("{}{workspace_id}", self.prefix)
    }

    fn warning(&self) -> Option<(String, String)> {
        if let [target] = self.targets.as_slice() {
            let reasons = target.reasons(self.lang);
            return (!reasons.is_empty()).then(|| {
                (
                    trf(self.lang, "\"{0}\"をアーカイブしますか？", &[&target.name]),
                    reasons.join("\n"),
                )
            });
        }
        let reasons = self
            .targets
            .iter()
            .filter_map(|target| {
                let reasons = target.reasons(self.lang);
                (!reasons.is_empty())
                    .then(|| trf(self.lang, "{0}：{1}", &[&target.name, &reasons.join(", ")]))
            })
            .collect::<Vec<_>>();
        (!reasons.is_empty()).then(|| {
            (
                trf(
                    self.lang,
                    "{0}件のワークスペースをアーカイブしますか？",
                    &[&self.targets.len().to_string()],
                ),
                reasons.join("\n"),
            )
        })
    }
}

#[derive(Debug)]
struct Snapshot {
    workspace: Workspace,
    tabs: WorkspaceLayout,
}

impl Snapshot {
    fn update(&mut self, row: &mut Workspace) {
        // As in State::replace_live_workspaces, directory rows don't carry history.
        for agent in &mut row.agents {
            if let Some(previous) = self.workspace.agents.iter_mut().find(|a| a.id == agent.id) {
                agent.timeline = std::mem::take(&mut previous.timeline);
            }
        }
        // The in-flight archive's spinner must not survive rollback or undo.
        row.archiving_at = None;
        std::mem::swap(&mut self.workspace, row);
    }
}

#[derive(Debug, Default)]
struct Batch {
    /// The prefix of the plan that started it.
    id: String,
    pending: BTreeSet<String>,
    hidden: BTreeMap<String, Snapshot>,
    errors: Vec<String>,
    blocked: BTreeMap<String, Vec<WorkspaceArchiveWarning>>,
    owns_toast: bool,
    undoable: bool,
}

#[derive(Debug)]
struct Undo {
    acknowledged: bool,
    listed: bool,
}

#[derive(Debug)]
struct Toast {
    message: String,
    expires: Instant,
}

#[derive(Debug, Default)]
pub(crate) struct ArchiveState {
    selection: Option<Selection>,
    plan: Option<Plan>,
    batches: Vec<Batch>,
    // Directory upserts can race both archive and undo responses.
    suppressed: BTreeSet<String>,
    undoing: BTreeMap<String, Undo>,
    notice: Option<Toast>,
    toast: Option<Toast>,
}

pub(crate) fn selecting(state: &State) -> bool {
    state.archive.selection.is_some()
}

pub(crate) fn selected(state: &State, id: &str) -> bool {
    state
        .archive
        .selection
        .as_ref()
        .is_some_and(|s| s.ids.iter().any(|key| key == id))
}

pub(crate) fn confirming(state: &State) -> bool {
    state
        .archive
        .plan
        .as_ref()
        .is_some_and(|p| p.checking.is_empty())
}

pub(crate) fn busy(state: &State, id: &str) -> bool {
    state
        .workspaces
        .iter()
        .any(|row| row.id == id && row_busy(state, row))
}

pub(crate) fn row_busy(state: &State, row: &Workspace) -> bool {
    row.archiving_at.is_some()
        || state.archive.undoing.contains_key(&row.id)
        || state
            .archive
            .plan
            .as_ref()
            .is_some_and(|plan| plan.show_spinner_at.is_none() && plan.checking.contains(&row.id))
}

fn visible_order(state: &State) -> Vec<String> {
    let displayed = crate::state::displayed_host_id(state);
    crate::sidebar_layout::display_blocks(state)
        .into_iter()
        .flat_map(|block| block.rows.leading.into_iter().chain(block.rows.visible))
        .filter(|w| crate::sidebar_model::workspace_host(w, &displayed) == displayed)
        .filter(|w| w.archiving_at.is_none() && !state.archive.undoing.contains_key(&w.id))
        .map(|w| w.id.clone())
        .collect()
}

/// Returns false only when the press should navigate normally.
pub(crate) fn press(state: &mut State, id: &str, shift: bool) -> bool {
    if busy(state, id) {
        return true;
    }
    if !selecting(state) && !shift {
        return false;
    }
    if state.archive.plan.is_some() {
        return true;
    }
    state.row_menu = None;
    let order = shift.then(|| visible_order(state));
    let selection = state
        .archive
        .selection
        .get_or_insert_with(Selection::default);
    if let (Some(order), Some(anchor)) = (order, &selection.anchor)
        && let Some(start) = order.iter().position(|key| key == anchor)
        && let Some(end) = order.iter().position(|key| key == id)
    {
        let base = selection.base.get_or_insert_with(|| selection.ids.clone());
        selection.ids.clone_from(base);
        for key in &order[start.min(end)..=start.max(end)] {
            if !selection.ids.contains(key) {
                selection.ids.push(key.clone());
            }
        }
    } else {
        selection.base = None;
        selection.anchor = Some(id.to_owned());
        if let Some(index) = selection.ids.iter().position(|key| key == id) {
            if !shift {
                selection.ids.remove(index);
            }
        } else {
            selection.ids.push(id.to_owned());
        }
    }
    true
}

pub(crate) fn reconcile(state: &mut State) {
    if let Some(selection) = &mut state.archive.selection {
        let available = |id: &String| {
            state.workspaces.iter().any(|w| {
                &w.id == id
                    && (state.sidebar_layout.show_background || !w.background)
                    && w.archiving_at.is_none()
            })
        };
        selection.ids.retain(available);
        if let Some(base) = &mut selection.base {
            base.retain(available);
        }
        if selection.anchor.as_ref().is_some_and(|id| !available(id)) {
            selection.anchor = None;
        }
    }
}

fn cancel(state: &mut State) {
    state.archive.plan = None;
}

pub(crate) fn cancel_plan(state: &mut State) -> bool {
    state.archive.plan.take().is_some()
}

pub(crate) fn escape(state: &mut State) -> bool {
    cancel_plan(state) || state.archive.selection.take().is_some()
}

pub(crate) fn shortcut(state: &mut State) {
    let ids = match &state.archive.selection {
        Some(selection) => selection.ids.clone(),
        None => vec![state.selected_workspace.clone()],
    };
    begin(state, ids);
}

pub(crate) fn can_start(state: &State, row: &Workspace) -> bool {
    !selecting(state) && state.archive.plan.is_none() && !row_busy(state, row)
}

pub(crate) fn archive(state: &mut State, id: &str) {
    if !selecting(state) {
        begin(state, vec![id.to_owned()]);
    }
}

fn begin(state: &mut State, ids: Vec<String>) {
    if state.archive.plan.is_some() || ids.is_empty() {
        return;
    }
    state.row_menu = None;
    if state.live_mode && !state.is_connected() {
        toast(state, tr(state.settings.lang(), DISCONNECTED));
        return;
    }
    let mut plan = Plan::new(state.settings.lang());
    // The host judges the whole selection at once: it only deletes a shared worktree with
    // the last of its workspaces.
    let inspect = state.live_mode && state.row_actions.archive_warnings;
    for id in ids {
        let Some(row) = state.workspaces.iter().find(|row| row.id == id) else {
            continue;
        };
        if row.archiving_at.is_some()
            || state.archive.undoing.contains_key(&id)
            || state
                .archive
                .batches
                .iter()
                .any(|b| b.pending.contains(&id))
        {
            continue;
        }
        if row.kind == WorkspaceKind::Worktree && state.live_mode && !inspect {
            if !send_workspace_action(
                state,
                WorkspaceAction::Preflight {
                    workspace_id: plan.preflight_key(&id),
                    cwd: row.path.clone(),
                },
            ) {
                plan.error = Some(tr(state.settings.lang(), DISCONNECTED).to_owned());
                break;
            }
            plan.checking.insert(id.clone());
        }
        plan.targets.push(Target::new(state, row));
    }
    if inspect && !plan.targets.is_empty() {
        let workspace_ids = plan
            .targets
            .iter()
            .map(|t| t.id.clone())
            .collect::<Vec<_>>();
        plan.checking.extend(workspace_ids.iter().cloned());
        if !send_workspace_action(
            state,
            WorkspaceAction::Inspect {
                key: plan.prefix.clone(),
                workspace_ids,
            },
        ) {
            plan.error = Some(tr(state.settings.lang(), DISCONNECTED).to_owned());
        }
    }
    state.archive.plan = Some(plan);
    checked(state);
}

fn checked(state: &mut State) {
    let Some(plan) = &state.archive.plan else {
        return;
    };
    if let Some(error) = plan.error.clone() {
        cancel(state);
        toast(state, error);
    } else if plan.checking.is_empty() && plan.warning().is_none() {
        commit(state);
    }
}

fn redirect(state: &mut State, ids: &BTreeSet<String>) {
    if !ids.contains(&state.selected_workspace) {
        return;
    }
    // This shell has no standalone new-workspace route. Prefer another row in the same
    // project, then the first remaining workspace, and leave an empty shell if none remain.
    let project = state.selected_workspace().map(|row| &row.project_id);
    let next = state
        .visible_workspaces()
        .filter(|w| !ids.contains(&w.id) && w.archiving_at.is_none())
        .min_by_key(|w| Some(&w.project_id) != project)
        .map(|w| w.id.clone());
    if let Some(next) = next {
        select_workspace(state, &next);
    } else {
        state.selected_workspace.clear();
        state.selected_agent.clear();
        state.active_tab = Default::default();
        state.compose.pending_selection = None;
        state.sync_composer_owner();
        state.notify_selected_agent();
    }
}

fn archived_message(lang: Lang, count: usize) -> String {
    if count == 1 {
        tr(lang, "ワークスペースをアーカイブしました").to_owned()
    } else {
        trf(
            lang,
            "{0}件のワークスペースをアーカイブしました",
            &[&count.to_string()],
        )
    }
}

fn commit(state: &mut State) {
    let Some(plan) = state.archive.plan.take() else {
        return;
    };
    if plan.targets.is_empty() || !plan.checking.is_empty() {
        return;
    }
    if !plan.targets.iter().all(|target| {
        state.workspaces.iter().any(|row| {
            row.id == target.id
                && row.kind == target.kind
                && row.path == target.cwd
                && row.archiving_at.is_none()
        })
    }) {
        // Never transfer a confirmation to a changed checkout.
        toast(
            state,
            tr(
                state.settings.lang(),
                "ワークスペースのアーカイブに失敗しました",
            ),
        );
        return;
    }
    let pending: BTreeSet<_> = plan
        .targets
        .iter()
        .map(|target| target.id.clone())
        .collect();
    let offered = state
        .archive
        .toast
        .as_ref()
        .is_some_and(|toast| Instant::now() < toast.expires);
    let joined = plan
        .joins
        .as_ref()
        .filter(|_| offered)
        .and_then(|id| {
            let batches = &state.archive.batches;
            batches
                .iter()
                .position(|batch| &batch.id == id && batch.owns_toast && batch.undoable)
        })
        .map(|index| state.archive.batches.remove(index));
    let mut batch = joined.unwrap_or_else(|| Batch {
        id: plan.prefix.clone(),
        owns_toast: true,
        undoable: state.row_actions.undo,
        ..Batch::default()
    });
    batch.errors.clear();
    batch.pending.extend(pending);
    redirect(state, &batch.pending);
    state.files.retain(|(id, _), file| {
        if !batch.pending.contains(id) {
            return true;
        }
        file.close(state.bridge_commands.as_ref());
        false
    });
    state.publish_unsaved();
    state.archive.selection = None;
    for row in std::mem::take(&mut state.workspaces) {
        if batch.pending.contains(&row.id) {
            let tabs = state.workspace_tabs.remove(&row.id).unwrap_or_default();
            batch.hidden.insert(
                row.id.clone(),
                Snapshot {
                    workspace: row,
                    tabs,
                },
            );
        } else {
            state.workspaces.push(row);
        }
    }
    if state.live_mode {
        state
            .archive
            .suppressed
            .extend(batch.pending.iter().cloned());
    }
    dismiss(state);
    state.archive.toast = Some(Toast {
        message: archived_message(state.settings.lang(), batch.hidden.len()),
        expires: Instant::now() + UNDO_WINDOW,
    });
    state.archive.batches.push(batch);
    // Send all requests before processing replies, including for a mixed-risk batch.
    for target in plan.targets {
        if !state.live_mode {
            archived(state, &target.id, Answer::Archived);
        } else if !send_workspace_action(
            state,
            WorkspaceAction::Archive {
                workspace_id: target.id.clone(),
                force: target.dirty || !target.warnings.is_empty(),
            },
        ) {
            archived(
                state,
                &target.id,
                Answer::Failed(tr(state.settings.lang(), DISCONNECTED).to_owned()),
            );
        }
    }
}

/// Remove stale/archiving upserts until the corresponding directory removal, and keep
/// optimistic undo rows through intermediate removals while their restores are pending.
pub(crate) fn filter_directory(state: &mut State, rows: &mut Vec<Workspace>) {
    let archive = &mut state.archive;
    archive
        .suppressed
        .retain(|id| rows.iter().any(|w| &w.id == id));
    rows.retain_mut(|row| {
        if let Some(snapshot) = archive
            .batches
            .iter_mut()
            .filter(|batch| batch.pending.contains(&row.id))
            .find_map(|batch| batch.hidden.get_mut(&row.id))
        {
            snapshot.update(row);
            return false;
        }
        !archive.suppressed.contains(&row.id)
    });
    archive.undoing.retain(|id, undo| {
        undo.listed = rows.iter().any(|w| &w.id == id && w.archiving_at.is_none());
        if !undo.listed
            && let Some(row) = state.workspaces.iter().find(|w| &w.id == id)
        {
            rows.retain(|w| &w.id != id);
            rows.push(row.clone());
        }
        !(undo.listed && undo.acknowledged)
    });
    // External archives remove a directory row; a restored preview item reappears.
    // Ignore ordinary agent updates and transient rows from our own archive batch.
    if state.live_mode && crate::sidebar_actions::archives_supported(state) {
        let before = state.sidebar_archived.len();
        state.sidebar_archived.retain(|ws| {
            !rows
                .iter()
                .any(|row| row.id == ws.workspace_id && row.archiving_at.is_none())
        });
        if rows.len() < state.workspaces.len() || state.sidebar_archived.len() < before {
            crate::sidebar_actions::request_sidebar_archives(state);
        }
    }
}

fn restore(state: &mut State, snapshot: Snapshot) {
    let id = &snapshot.workspace.id;
    state.archive.suppressed.remove(id);
    if !state.workspaces.iter().any(|w| &w.id == id) {
        state.workspace_tabs.insert(id.clone(), snapshot.tabs);
        state.workspaces.push(snapshot.workspace);
        state.reconcile_workspace_tabs();
    }
}

enum Answer {
    Archived,
    Failed(String),
    /// Something changed on the host after its check.
    Blocked(Vec<WorkspaceArchiveWarning>),
}

fn archived(state: &mut State, id: &str, answer: Answer) {
    let Some(batch) = state
        .archive
        .batches
        .iter_mut()
        .find(|b| b.pending.contains(id))
    else {
        return;
    };
    batch.pending.remove(id);
    let rollback = match answer {
        Answer::Archived => None,
        _ if !batch.hidden.contains_key(id) => None,
        Answer::Failed(error) => {
            batch.errors.push(error);
            batch.hidden.remove(id)
        }
        Answer::Blocked(warnings) => {
            batch.blocked.insert(id.to_owned(), warnings);
            batch.hidden.remove(id)
        }
    };
    let done = batch.pending.is_empty();
    let batch_id = batch.id.clone();
    let blocked = if done {
        std::mem::take(&mut batch.blocked)
    } else {
        BTreeMap::new()
    };
    let remaining = batch.hidden.len();
    batch.undoable &= !batch.hidden.is_empty();
    let owns_toast = batch.owns_toast;
    let failure = match batch.errors.as_slice() {
        [] => None,
        [one] => Some(one.clone()),
        multiple => Some(trf(
            state.settings.lang(),
            "{0}件のワークスペースのアーカイブに失敗しました",
            &[&multiple.len().to_string()],
        )),
    };
    if let Some(snapshot) = rollback {
        restore(state, snapshot);
    }
    if done && let Some(message) = failure {
        // A late failure from an older batch must not reset the active window.
        if owns_toast && let Some(current) = &mut state.archive.toast {
            current.message = message;
            current.expires = Instant::now() + UNDO_WINDOW;
        } else {
            toast(state, message);
        }
    } else if !blocked.is_empty() && owns_toast {
        if remaining == 0 {
            state.archive.toast = None;
        } else if let Some(current) = &mut state.archive.toast {
            current.message = archived_message(state.settings.lang(), remaining);
        }
    }
    state
        .archive
        .batches
        .retain(|b| !b.pending.is_empty() || b.undoable);
    ask_again(state, blocked, batch_id);
}

/// Shows the host's new warnings for the rows it refused to archive. The rows are back.
fn ask_again(
    state: &mut State,
    blocked: BTreeMap<String, Vec<WorkspaceArchiveWarning>>,
    batch: String,
) {
    let lang = state.settings.lang();
    let mut plan = Plan::new(lang);
    plan.joins = Some(batch);
    plan.show_spinner_at = None;
    for (id, warnings) in &blocked {
        if let Some(row) = state.workspaces.iter().find(|row| &row.id == id) {
            plan.targets.push(Target {
                warnings: warnings.clone(),
                ..Target::new(state, row)
            });
        }
    }
    if plan.targets.is_empty() {
        return;
    }
    if state.archive.plan.is_some() {
        // Another archive is waiting for its own answer.
        let message = archive_warnings::summary(lang, &plan.targets[0].warnings);
        toast(state, message);
    } else {
        state.row_menu = None;
        state.archive.plan = Some(plan);
    }
}

pub(crate) fn restore_for_history(state: &mut State, id: &str) -> bool {
    if !send_workspace_action(
        state,
        WorkspaceAction::Undo {
            workspace_id: id.into(),
        },
    ) {
        return false;
    }
    release_for_history(state, id);
    true
}

pub(crate) fn release_for_history(state: &mut State, id: &str) {
    // Release only this row from an optimistic batch, leaving its siblings undoable.
    state.archive.suppressed.remove(id);
    for batch in &mut state.archive.batches {
        batch.hidden.remove(id);
        batch.undoable &= !batch.hidden.is_empty();
    }
}

pub(crate) fn undo(state: &mut State) -> bool {
    let Some(batch) = state.archive.batches.last_mut().filter(|b| b.undoable) else {
        return false;
    };
    if state
        .archive
        .toast
        .as_ref()
        .is_none_or(|t| Instant::now() >= t.expires)
    {
        dismiss(state);
        return false;
    }
    let hidden = std::mem::take(&mut batch.hidden);
    dismiss(state);
    for (id, snapshot) in hidden {
        if state.live_mode {
            if !send_workspace_action(
                state,
                WorkspaceAction::Undo {
                    workspace_id: id.clone(),
                },
            ) {
                toast(
                    state,
                    tr(state.settings.lang(), "アーカイブを元に戻せませんでした"),
                );
                continue;
            }
            state.archive.undoing.insert(
                id,
                Undo {
                    acknowledged: false,
                    listed: false,
                },
            );
        }
        restore(state, snapshot);
    }
    true
}

pub(crate) fn handle(state: &mut State, event: WorkspaceActionEvent) {
    match event {
        WorkspaceActionEvent::Preflight {
            workspace_id,
            result,
        } => {
            let Some(plan) = &mut state.archive.plan else {
                return;
            };
            let Some(workspace_id) = workspace_id.strip_prefix(&plan.prefix) else {
                return;
            };
            if !plan.checking.remove(workspace_id) {
                return;
            }
            match result {
                Ok((dirty, ahead)) => {
                    if let Some(target) = plan.targets.iter_mut().find(|t| t.id == workspace_id) {
                        target.dirty = dirty;
                        target.ahead = ahead;
                    }
                }
                Err(error) => plan.error = Some(error),
            }
            checked(state);
        }
        WorkspaceActionEvent::Inspected { key, result } => {
            let Some(plan) = &mut state.archive.plan else {
                return;
            };
            if plan.prefix != key || plan.checking.is_empty() {
                return;
            }
            plan.checking.clear();
            match result {
                Ok(mut warnings) => {
                    for target in &mut plan.targets {
                        target.warnings = warnings.remove(&target.id).unwrap_or_default();
                    }
                }
                Err(error) => plan.error = Some(error),
            }
            checked(state);
        }
        WorkspaceActionEvent::ArchiveBlocked {
            workspace_id,
            warnings,
        } => archived(state, &workspace_id, Answer::Blocked(warnings)),
        WorkspaceActionEvent::Archived {
            workspace_id,
            error,
        } => {
            let answer = error.map_or(Answer::Archived, Answer::Failed);
            archived(state, &workspace_id, answer);
            crate::sidebar_actions::request_sidebar_archives(state);
            crate::sidebar_actions::request_archives(state);
        }
        WorkspaceActionEvent::Undone {
            workspace_id,
            error,
        } => {
            crate::sidebar_actions::request_archives(state);
            if error.is_none() {
                state
                    .sidebar_archived
                    .retain(|ws| ws.workspace_id != workspace_id);
                crate::sidebar_actions::request_sidebar_archives(state);
            }
            crate::sidebar_actions::history_workspace_restored(
                state,
                &workspace_id,
                error.as_deref(),
            );
            let Some(undo) = state.archive.undoing.get_mut(&workspace_id) else {
                return;
            };
            undo.acknowledged = true;
            if error.is_some() || undo.listed {
                state.archive.undoing.remove(&workspace_id);
            }
            if error.is_some() {
                redirect(state, &BTreeSet::from([workspace_id.clone()]));
                state.workspaces.retain(|w| w.id != workspace_id);
                state.workspace_tabs.remove(&workspace_id);
                toast(
                    state,
                    tr(state.settings.lang(), "アーカイブを元に戻せませんでした"),
                );
            }
        }
        _ => {}
    }
}

pub(crate) fn disconnect(state: &mut State) {
    let archive = std::mem::take(&mut state.archive);
    let failed = archive.plan.is_some()
        || !archive.undoing.is_empty()
        || archive
            .batches
            .iter()
            .any(|batch| !batch.pending.is_empty());
    for batch in archive.batches {
        for (id, snapshot) in batch.hidden {
            if batch.pending.contains(&id) {
                restore(state, snapshot);
            }
        }
    }
    if failed {
        toast(state, tr(state.settings.lang(), DISCONNECTED));
    }
}

fn dismiss(state: &mut State) {
    state.archive.toast = None;
    for batch in &mut state.archive.batches {
        batch.owns_toast = false;
        batch.undoable = false;
    }
    state
        .archive
        .batches
        .retain(|batch| !batch.pending.is_empty());
}

pub(crate) fn toast(state: &mut State, message: impl Into<String>) {
    state.archive.notice = Some(Toast {
        message: message.into(),
        expires: Instant::now() + Duration::from_millis(2200),
    });
}

#[cfg(test)]
pub(crate) fn take_toast(state: &mut State) -> Option<String> {
    state.archive.notice.take().map(|toast| toast.message)
}

pub(crate) fn tick(state: &mut State, tx: &mut Tx) -> bool {
    let mut changed = false;
    let now = Instant::now();
    if let Some(plan) = &mut state.archive.plan
        && let Some(at) = plan.show_spinner_at
    {
        if now >= at {
            plan.show_spinner_at = None;
            changed = true;
        } else {
            tx.wake_after_key(WakeKey::new(0x61726368), at - now);
        }
    }
    if let Some(notice) = &state.archive.notice {
        if now >= notice.expires {
            state.archive.notice = None;
            changed = true;
        } else {
            tx.wake_after_key(WakeKey::new(0x6e6f7469), notice.expires - now);
        }
    }
    if let Some(toast) = &state.archive.toast {
        if now >= toast.expires {
            dismiss(state);
            changed = true;
        } else {
            tx.wake_after_key(WakeKey::new(0x746f6173), toast.expires - now);
        }
    }
    clear_hidden_selection(state, f32::INFINITY) || changed
}

pub(crate) fn clear_hidden_selection(state: &mut State, width: f32) -> bool {
    selecting(state) && !state.sidebar_visible_at(width) && state.archive.selection.take().is_some()
}

fn card(state: &State, t: &Theme) -> El {
    let width = if state.sidebar_visible() {
        state.visible_sidebar_width()
    } else {
        state
            .sidebar_layout
            .width
            .min(State::sidebar_window_width())
    };
    toast_card(t).max_w((width - 16.0).max(0.0))
}

pub(crate) fn toast_card(t: &Theme) -> El {
    let (blur, alpha) = if t.dark { (8.0, 0.20) } else { (16.0, 0.04) };
    row()
        .center_y()
        .gap(12.0)
        .padding(6.0)
        .pl(14.0)
        .radius(20.0)
        .fill(t.surface0)
        .border(1.0, t.border)
        .border_layout()
        .shadow(4.0, blur, Color::BLACK.alpha(alpha))
}

fn button(key: &str, label: &str, t: &Theme, enabled: bool) -> El {
    row()
        .key(key)
        .role("button")
        .label(label)
        .focusable(enabled)
        .disabled(!enabled)
        .center()
        .h(28.0)
        .px(13.0)
        .radius(14.0)
        .fill(t.surface3)
        .hover_fill(t.surface4)
        .opacity(if enabled { 1.0 } else { 0.5 })
        .child(
            text(label.to_owned())
                .font(type_scale::sm_medium())
                .color(t.foreground),
        )
}

fn selection_bar(state: &State, t: &Theme, count: usize) -> El {
    let ready = state.archive.plan.is_none();
    let exit = el()
        .key("workspace-selection-exit")
        .role("button")
        .label(tr(state.settings.lang(), "選択を終了"))
        .help(tr(state.settings.lang(), "選択を終了"))
        .help_keys(["Esc"])
        .size(28.0, 28.0)
        .center()
        .radius(14.0)
        .hover_fill(t.interaction_highlight)
        .focusable(ready)
        .disabled(!ready)
        .child(icon(&icons::X, metrics::ICON_SM).color(t.foreground_muted))
        .on_press(|state: &mut State| {
            escape(state);
        });
    card(state, t)
        .key("workspace-selection-toast")
        .role("group")
        .child(
            text(trf(
                state.settings.lang(),
                "{0}件選択中",
                &[&count.to_string()],
            ))
            .key("workspace-selection-count")
            .font(type_scale::base())
            .color(t.foreground)
            .shrink()
            .min_w(0.0)
            .truncate(),
        )
        .child(
            row()
                .center_y()
                .gap(4.0)
                .child(
                    button(
                        "workspace-selection-archive",
                        tr(state.settings.lang(), "アーカイブ"),
                        t,
                        ready && count > 0,
                    )
                    .on_press(shortcut),
                )
                .child(exit),
        )
}

fn notification(state: &State, t: &Theme, notice: &Toast, archive: bool, undoable: bool) -> El {
    let mut card = card(state, t)
        .key(if archive {
            "workspace-archived-toast"
        } else {
            "sidebar-toast"
        })
        .role("alert")
        .label(notice.message.clone())
        .child(
            text(notice.message.clone())
                .font(type_scale::base())
                .color(t.foreground)
                .shrink()
                .min_w(0.0)
                .wrap(),
        );
    if undoable {
        card.push_child(
            button(
                "workspace-archived-toast-undo",
                tr(state.settings.lang(), "元に戻す"),
                t,
                true,
            )
            .help(tr(state.settings.lang(), "元に戻す"))
            .help_keys(crate::shortcuts::caps(crate::shortcuts::UNDO, state))
            .on_press(|state: &mut State| {
                undo(state);
            }),
        );
    } else {
        card = card.px(12.0).py(8.0);
    }
    card
}

fn notifications(state: &State, t: &Theme) -> (El, f32) {
    let notice = state.archive.notice.as_ref();
    let mut cards = col()
        .pin(Some(8.0), None, Some(8.0), Some(8.0))
        .items_center()
        .gap(8.0);
    let mut clearance = 16.0;
    if let Some(notice) = notice {
        cards.push_child(notification(state, t, notice, false, false));
        clearance += 64.0;
    }
    if let Some(toast) = &state.archive.toast {
        cards.push_child(notification(
            state,
            t,
            toast,
            true,
            state.archive.batches.last().is_some_and(|b| b.undoable),
        ));
        clearance += 64.0;
    }
    (cards, clearance)
}

/// Anchor to the list, above the footer. The extra trailing scroll padding lets the last
/// workspace clear the floating controls without moving the preceding rows.
pub(crate) fn stage(state: &State, t: &Theme, mut list: El) -> El {
    let selection = state.archive.selection.as_ref();
    let notice = state.archive.notice.as_ref();
    if selection.is_none() && notice.is_none() && state.archive.toast.is_none() {
        return list;
    }
    let (mut cards, mut clearance) = notifications(state, t);
    if let Some(selection) = selection {
        cards.push_child(selection_bar(state, t, selection.ids.len()));
        clearance += 50.0;
    }
    list.set_pb(clearance);
    col()
        .key("sidebar-toast-stage")
        .w_full()
        .grow(1.0)
        .min_h(0.0)
        .child(list)
        .child(cards)
}

pub(crate) fn overlay(state: &State, t: &Theme, kit: &Kit, layer: &mut Vec<El>) {
    if !state.sidebar_visible() && (state.archive.notice.is_some() || state.archive.toast.is_some())
    {
        layer.push(notifications(state, t).0);
    }
    let Some((title, message)) = state
        .archive
        .plan
        .as_ref()
        .filter(|p| p.checking.is_empty())
        .and_then(Plan::warning)
    else {
        return;
    };
    let actions = row()
        .gap(8.0)
        .child(action_button(
            "workspace-archive-cancel",
            tr(state.settings.lang(), "キャンセル"),
            tr(state.settings.lang(), "キャンセル"),
            true,
            t.surface3,
            t.foreground,
            |state, _| cancel(state),
        ))
        .child(action_button(
            "workspace-archive-confirm",
            tr(state.settings.lang(), "アーカイブ"),
            tr(state.settings.lang(), "アーカイブ"),
            true,
            t.destructive,
            Color::WHITE,
            |state, _| commit(state),
        ));
    Dialog::new("workspace-archive-dialog", title.clone())
        .open(true)
        .width(460.0)
        .fit()
        .header(false)
        .child(
            col()
                .w_full()
                .padding(20.0)
                .gap(12.0)
                .child(
                    text(title)
                        .w_full()
                        .wrap()
                        .font(type_scale::xl())
                        .color(t.foreground),
                )
                .child(
                    text(message)
                        .w_full()
                        .wrap()
                        .font(type_scale::base())
                        .color(t.foreground_muted),
                ),
        )
        .footer(actions)
        .on_close(cancel)
        .build(kit, layer);
}

pub(crate) fn scene(state: &mut State) {
    let id = state.selected_workspace.clone();
    if let Some(row) = state.workspaces.iter_mut().find(|row| row.id == id) {
        row.kind = WorkspaceKind::Worktree;
        let git = row.git.get_or_insert_default();
        git.is_dirty = true;
        git.ahead = Some(2);
        archive(state, &id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bridge::BridgeCommand;
    use std::sync::mpsc::{Receiver, channel};

    fn live() -> (State, Receiver<BridgeCommand>) {
        let (tx, rx) = channel();
        let mut state = State::default();
        state.live_mode = true;
        state.bridge_commands = Some(tx);
        (state, rx)
    }

    fn actions(rx: &Receiver<BridgeCommand>) -> Vec<WorkspaceAction> {
        rx.try_iter()
            .filter_map(|command| match command {
                BridgeCommand::WorkspaceAction(action) => Some(action),
                _ => None,
            })
            .collect()
    }

    fn checked_row(state: &mut State, id: &str, result: Result<(bool, u64), String>) {
        handle(
            state,
            WorkspaceActionEvent::Preflight {
                workspace_id: state.archive.plan.as_ref().unwrap().preflight_key(id),
                result,
            },
        );
    }

    #[test]
    fn archive_protects_unsaved_files_in_single_and_bulk_actions() {
        use crate::state::file_tab::open_dirty_file;
        const PATH: &str = "draft.txt";

        for bulk in [false, true] {
            let mut state = State::default();
            let id = state.selected_workspace.clone();
            for row in &mut state.workspaces {
                row.kind = crate::state::WorkspaceKind::Directory;
            }
            open_dirty_file(&mut state, PATH);
            let count = state.workspaces.len();
            if bulk {
                press(&mut state, "ws-plugins", true);
                press(&mut state, &id, false);
            }
            let start = |s: &mut State| {
                if bulk {
                    shortcut(s);
                } else {
                    archive(s, &id);
                }
            };
            start(&mut state);
            assert!(confirming(&state));
            let (_, warning) = state.archive.plan.as_ref().unwrap().warning().unwrap();
            assert!(warning.contains(PATH) && warning.contains("未保存"));
            assert!(cancel_plan(&mut state));
            assert_eq!(state.workspaces.len(), count);
            assert_eq!(state.file_tab(PATH).unwrap().edit.text, "edited");
            start(&mut state);
            assert!(confirming(&state));
            let spec = crate::spec();
            let mut rt = rune::Runtime::new(state, spec.view, spec.size, rune::Env::new(true, 1.0));
            rt.frame(0.);
            rt.click("workspace-archive-confirm");
            assert_eq!(rt.state.workspaces.len(), count - if bulk { 2 } else { 1 });
            assert!(!rt.state.workspaces.iter().any(|row| row.id == id));
            assert!(!rt.state.files.contains_key(&(id, PATH.into())));
        }
    }

    #[test]
    fn range_skips_collapsed_sections_in_flat_order() {
        let mut state = State::default();
        state.sidebar_layout.grouping = crate::sidebar_layout::Grouping::None;
        state.sidebar_layout.collapsed.pinned = true;
        state.sidebar_layout.sort = crate::sidebar_layout::Sort::StatusChange;
        for (id, day) in [("ws-paseo", 3), ("ws-libesim-317", 2), ("ws-plugins", 1)] {
            let row = state.workspaces.iter_mut().find(|w| w.id == id).unwrap();
            row.status_entered_at = Some(format!("2099-01-{day:02}T00:00:00Z"));
        }
        let order = visible_order(&state);
        assert!(!order.iter().any(|id| id == "ws-archlinux"));
        assert_eq!(&order[..3], ["ws-paseo", "ws-libesim-317", "ws-plugins"]);
        assert!(press(&mut state, "ws-paseo", true));
        assert!(press(&mut state, "ws-plugins", true));
        assert_eq!(state.archive.selection.as_ref().unwrap().ids, order[..3]);
    }

    #[test]
    fn selection_ranges_shrink_drop_missing_rows_and_own_empty_shortcuts() {
        let mut state = State::default();
        let order = visible_order(&state);
        let active = state.selected_workspace.clone();
        assert!(!press(&mut state, &order[0], false));
        assert!(press(&mut state, &order[0], true));
        assert!(press(&mut state, &order[4], true));
        assert!(order[..5].iter().all(|id| selected(&state, id)));
        press(&mut state, &order[2], true);
        assert_eq!(state.archive.selection.as_ref().unwrap().ids, order[..3]);
        press(&mut state, &order[0], false);
        state.workspaces.retain(|w| w.id != order[1]);
        reconcile(&mut state);
        assert!(!selected(&state, &order[1]));
        press(&mut state, &order[2], false);
        shortcut(&mut state);
        assert!(selecting(&state));
        assert_eq!(state.selected_workspace, active);
        assert!(escape(&mut state));
        assert!(!escape(&mut state));
    }

    #[test]
    fn a_checking_host_answers_for_the_whole_selection_and_a_refusal_asks_again() {
        let warning = |message: &str| WorkspaceArchiveWarning {
            message: message.into(),
            ..Default::default()
        };
        let (mut state, rx) = live();
        state.row_actions.archive_warnings = true;
        state.workspaces[0].kind = WorkspaceKind::Worktree;
        press(&mut state, "ws-paseo", true);
        press(&mut state, "ws-plugins", false);
        shortcut(&mut state);
        let [WorkspaceAction::Inspect { key, workspace_ids }] = &actions(&rx)[..] else {
            panic!("one check for both rows");
        };
        assert_eq!(workspace_ids, &["ws-paseo", "ws-plugins"]);
        let answer = |key: &str| WorkspaceActionEvent::Inspected {
            key: key.to_owned(),
            result: Ok([("ws-plugins".to_owned(), vec![warning("Paid server")])].into()),
        };
        handle(&mut state, answer("0:"));
        assert!(!confirming(&state));
        handle(&mut state, answer(key));
        assert_eq!(
            state.archive.plan.as_ref().unwrap().warning().unwrap().1,
            "Counter panel probe：Paid server"
        );
        commit(&mut state);
        let archive = |id: &str, force| WorkspaceAction::Archive {
            workspace_id: id.into(),
            force,
        };
        assert_eq!(
            actions(&rx),
            [archive("ws-paseo", false), archive("ws-plugins", true)]
        );

        // The row comes back with the host's new reason, and confirming it forces the archive.
        handle(
            &mut state,
            WorkspaceActionEvent::ArchiveBlocked {
                workspace_id: "ws-paseo".into(),
                warnings: vec![warning("Agent runs")],
            },
        );
        assert!(!confirming(&state));
        archived(&mut state, "ws-plugins", Answer::Archived);
        assert!(confirming(&state));
        assert!(state.workspaces.iter().any(|w| w.id == "ws-paseo"));
        assert_eq!(
            state.archive.toast.as_ref().unwrap().message,
            "ワークスペースをアーカイブしました"
        );
        assert_eq!(
            state.archive.plan.as_ref().unwrap().warning().unwrap().1,
            "Agent runs"
        );
        commit(&mut state);
        assert_eq!(actions(&rx), [archive("ws-paseo", true)]);
        // It joins the first archive, so one undo restores both.
        assert_eq!(
            state.archive.toast.as_ref().unwrap().message,
            "2件のワークスペースをアーカイブしました"
        );
        archived(&mut state, "ws-paseo", Answer::Archived);
        assert!(undo(&mut state));
        assert_eq!(
            actions(&rx),
            ["ws-paseo", "ws-plugins"].map(|id| WorkspaceAction::Undo {
                workspace_id: id.into()
            })
        );
    }

    #[test]
    fn a_checking_host_without_warnings_archives_at_once() {
        let (mut state, rx) = live();
        state.row_actions.archive_warnings = true;
        begin(&mut state, vec!["ws-paseo".into()]);
        let [WorkspaceAction::Inspect { key, .. }] = &actions(&rx)[..] else {
            panic!();
        };
        handle(
            &mut state,
            WorkspaceActionEvent::Inspected {
                key: key.clone(),
                result: Ok(Default::default()),
            },
        );
        assert!(matches!(
            &actions(&rx)[..],
            [WorkspaceAction::Archive { force: false, .. }]
        ));
        begin(&mut state, vec!["ws-plugins".into()]);
        let [WorkspaceAction::Inspect { key, .. }] = &actions(&rx)[..] else {
            panic!();
        };
        handle(
            &mut state,
            WorkspaceActionEvent::Inspected {
                key: key.clone(),
                result: Err("failed".into()),
            },
        );
        assert!(state.archive.plan.is_none());
        assert_eq!(state.archive.notice.as_ref().unwrap().message, "failed");
        assert!(actions(&rx).is_empty());
    }

    #[test]
    fn bulk_confirm_once_force_only_dirty_rollback_and_undo_the_rest() {
        let (mut state, rx) = live();
        let mut stale = state.workspaces.clone();
        let old_tabs = state.workspace_tabs["ws-paseo"].clone();
        state.workspaces[0].kind = WorkspaceKind::Worktree;
        state.workspaces[1].kind = WorkspaceKind::Worktree;
        press(&mut state, "ws-paseo", true);
        press(&mut state, "ws-plugins", false);
        press(&mut state, "ws-awayuki-spec", false);
        shortcut(&mut state);
        shortcut(&mut state);
        assert!(matches!(
            actions(&rx).as_slice(),
            [
                WorkspaceAction::Preflight { .. },
                WorkspaceAction::Preflight { .. }
            ]
        ));
        checked_row(&mut state, "ws-plugins", Ok((false, 3)));
        assert!(actions(&rx).is_empty());
        assert!(!confirming(&state));
        checked_row(&mut state, "ws-paseo", Ok((true, 0)));
        let (title, message) = state.archive.plan.as_ref().unwrap().warning().unwrap();
        assert_eq!(title, "3件のワークスペースをアーカイブしますか？");
        assert_eq!(
            message,
            "fix-bookmarks-author-acct：未コミットの変更（11行追加, 1行削除）\nCounter panel probe：3件の未プッシュコミット"
        );
        assert!(actions(&rx).is_empty());
        commit(&mut state);
        assert!(!selecting(&state));
        assert_ne!(state.selected_workspace, "ws-paseo");
        assert_eq!(
            actions(&rx),
            [
                WorkspaceAction::Archive {
                    workspace_id: "ws-paseo".into(),
                    force: true
                },
                WorkspaceAction::Archive {
                    workspace_id: "ws-plugins".into(),
                    force: false
                },
                WorkspaceAction::Archive {
                    workspace_id: "ws-awayuki-spec".into(),
                    force: false
                },
            ]
        );
        assert_eq!(
            state.archive.toast.as_ref().unwrap().message,
            "3件のワークスペースをアーカイブしました"
        );
        filter_directory(&mut state, &mut stale);
        assert!(!stale.iter().any(|w| w.id == "ws-paseo"));
        archived(
            &mut state,
            "ws-plugins",
            Answer::Failed("failed".to_owned()),
        );
        assert!(state.workspaces.iter().any(|w| w.id == "ws-plugins"));
        archived(
            &mut state,
            "ws-awayuki-spec",
            Answer::Failed("failed".to_owned()),
        );
        archived(&mut state, "ws-paseo", Answer::Archived);
        assert_eq!(
            state.archive.toast.as_ref().unwrap().message,
            "2件のワークスペースのアーカイブに失敗しました"
        );
        assert!(undo(&mut state));
        assert!(!undo(&mut state));
        assert_eq!(state.workspace_tabs["ws-paseo"], old_tabs);
        assert_eq!(
            actions(&rx),
            [WorkspaceAction::Undo {
                workspace_id: "ws-paseo".into()
            }]
        );
        handle(
            &mut state,
            WorkspaceActionEvent::Undone {
                workspace_id: "ws-paseo".into(),
                error: Some("gone".to_owned()),
            },
        );
        assert!(!state.workspaces.iter().any(|w| w.id == "ws-paseo"));
        assert_eq!(
            state.archive.notice.unwrap().message,
            "アーカイブを元に戻せませんでした"
        );
    }

    #[test]
    fn failed_archive_restores_latest_hidden_directory_row_and_local_history() {
        use crate::bridge::BridgeEvent;

        let (mut state, _commands) = live();
        let (events, receiver) = channel();
        state.bridge_events = Some(receiver);
        let id = "ws-paseo";
        let tabs = state.workspace_tabs[id].clone();
        let mut row = state.selected_workspace().unwrap().clone();
        let timeline = std::mem::take(&mut row.agents[0].timeline);
        row.agents[1].timeline.clear();
        row.agents.reverse();
        archive(&mut state, id);

        for title in ["Renamed", "Latest"] {
            row.title = Some(title.into());
            row.labels = vec![format!("{title} label")];
            row.archiving_at = Some("2026-12-14T00:00:00Z".into());
            let mut workspaces = state.workspaces.clone();
            workspaces.push(row.clone());
            events.send(BridgeEvent::Directory { workspaces }).unwrap();
            crate::live::poll(&mut state, 0.0, &mut Tx::default());
            assert!(!state.workspaces.iter().any(|w| w.id == id));
        }
        events
            .send(BridgeEvent::WorkspaceAction(
                WorkspaceActionEvent::Archived {
                    workspace_id: id.into(),
                    error: Some("failed".into()),
                },
            ))
            .unwrap();
        crate::live::poll(&mut state, 0.0, &mut Tx::default());
        let restored = state.workspaces.iter().find(|w| w.id == id).unwrap();
        assert_eq!(restored.display_title(), "Latest");
        assert_eq!(restored.labels, ["Latest label"]);
        assert_eq!(restored.agents[1].timeline, timeline);
        assert_eq!(state.workspace_tabs[id], tabs);
        assert!(!busy(&state, id));
    }

    #[test]
    fn failed_check_or_canceled_warning_never_archives() {
        let (mut state, rx) = live();
        state.workspaces[0].kind = WorkspaceKind::Worktree;
        press(&mut state, "ws-paseo", true);
        press(&mut state, "ws-plugins", false);
        shortcut(&mut state);
        checked_row(&mut state, "ws-paseo", Err("checkout failed".to_owned()));
        assert!(selecting(&state));
        assert_eq!(
            state.archive.notice.as_ref().unwrap().message,
            "checkout failed"
        );
        shortcut(&mut state);
        checked_row(&mut state, "ws-paseo", Ok((false, 2)));
        assert!(confirming(&state));
        assert!(escape(&mut state));
        assert!(!confirming(&state));
        assert!(selecting(&state));
        assert!(
            actions(&rx)
                .iter()
                .all(|a| matches!(a, WorkspaceAction::Preflight { .. }))
        );
    }

    #[test]
    fn undo_before_archive_finished_restores_even_on_intermediate_directory_updates() {
        let (mut state, rx) = live();
        archive(&mut state, "ws-plugins");
        let mut missing = state.workspaces.clone();
        assert!(undo(&mut state));
        assert!(matches!(
            actions(&rx).as_slice(),
            [
                WorkspaceAction::Archive { force: false, .. },
                WorkspaceAction::Undo { .. }
            ]
        ));
        filter_directory(&mut state, &mut missing);
        assert!(missing.iter().any(|w| w.id == "ws-plugins"));
        archived(&mut state, "ws-plugins", Answer::Failed("canceled".into()));
        handle(
            &mut state,
            WorkspaceActionEvent::Undone {
                workspace_id: "ws-plugins".into(),
                error: None,
            },
        );
        assert!(state.archive.toast.is_none());
        assert!(state.workspaces.iter().any(|w| w.id == "ws-plugins"));
    }

    #[test]
    fn late_failure_and_copy_do_not_take_over_a_newer_undo_window() {
        let (mut state, rx) = live();
        archive(&mut state, "ws-plugins");
        archive(&mut state, "ws-awayuki-spec");
        let deadline = state.archive.toast.as_ref().unwrap().expires;
        toast(&mut state, "パスをコピーしました");
        archived(
            &mut state,
            "ws-plugins",
            Answer::Failed("old failure".into()),
        );
        assert_eq!(
            state.archive.notice.as_ref().unwrap().message,
            "old failure"
        );
        assert_eq!(state.archive.toast.as_ref().unwrap().expires, deadline);
        actions(&rx);
        assert!(undo(&mut state));
        assert_eq!(
            actions(&rx),
            [WorkspaceAction::Undo {
                workspace_id: "ws-awayuki-spec".to_owned()
            }]
        );
    }

    #[test]
    fn undo_ack_before_remove_keeps_row_and_blocks_rearchive_until_relisted() {
        let (mut state, rx) = live();
        archive(&mut state, "ws-plugins");
        archived(&mut state, "ws-plugins", Answer::Archived);
        let mut delayed_remove = state.workspaces.clone();
        assert!(undo(&mut state));
        handle(
            &mut state,
            WorkspaceActionEvent::Undone {
                workspace_id: "ws-plugins".to_owned(),
                error: None,
            },
        );
        actions(&rx);
        filter_directory(&mut state, &mut delayed_remove);
        assert!(delayed_remove.iter().any(|w| w.id == "ws-plugins"));
        archive(&mut state, "ws-plugins");
        assert!(actions(&rx).is_empty());
        assert!(busy(&state, "ws-plugins"));
        let mut restored = state.workspaces.clone();
        filter_directory(&mut state, &mut restored);
        assert!(!busy(&state, "ws-plugins"));
    }

    #[test]
    fn archive_undo_gate_expiry_and_disconnect() {
        let (mut state, rx) = live();
        state.row_actions.undo = false;
        archive(&mut state, "ws-plugins");
        assert!(!undo(&mut state));
        disconnect(&mut state);
        assert!(state.workspaces.iter().any(|w| w.id == "ws-plugins"));
        state.row_actions.undo = true;
        archive(&mut state, "ws-plugins");
        archived(&mut state, "ws-plugins", Answer::Archived);
        let notice = state.archive.toast.as_mut().unwrap();
        assert_eq!(notice.message, "ワークスペースをアーカイブしました");
        assert_eq!(UNDO_WINDOW, Duration::from_secs(6));
        notice.expires -= UNDO_WINDOW;
        assert!(tick(&mut state, &mut Tx::default()));
        assert!(!undo(&mut state));
        assert!(state.archive.batches.is_empty());
        assert!(
            actions(&rx)
                .iter()
                .all(|a| matches!(a, WorkspaceAction::Archive { .. }))
        );
    }

    #[test]
    fn resize_clears_bulk_selection_only_when_sidebar_disappears() {
        let mut state = State::default();
        press(&mut state, "ws-plugins", true);
        press(&mut state, "ws-paseo", false);
        let mut rt = rune::Runtime::new(state, crate::view, (600., 800.), rune::Env::new(true, 1.));
        rt.frame(0.);
        assert_eq!(rt.state.archive.selection.as_ref().unwrap().ids.len(), 2);
        rt.set_viewport((599., 800.), 1.);
        rt.frame(0.016);
        rt.frame(0.016);
        assert!(rt.state.sidebar_open);
        assert!(!selecting(&rt.state));
    }

    #[test]
    fn selection_bar_buttons_exit_or_archive_without_navigating() {
        let mut state = State::default();
        press(&mut state, "ws-plugins", true);
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.click("workspace-selection-exit");
        rt.frame(1.0 / 60.0);
        assert!(!selecting(&rt.state));
        rt.update(|state, _| {
            press(state, "ws-plugins", true);
        });
        rt.frame(1.0 / 60.0);
        rt.click("workspace-selection-archive");
        rt.frame(1.0 / 60.0);
        assert!(!selecting(&rt.state));
        assert!(!rt.state.workspaces.iter().any(|w| w.id == "ws-plugins"));
        assert_eq!(rt.state.selected_workspace, "ws-paseo");
    }

    #[test]
    fn dialog_and_toast_buttons_drive_real_archive_and_undo_actions() {
        let mut state = State::default();
        scene(&mut state);
        let (title, body) = state.archive.plan.as_ref().unwrap().warning().unwrap();
        assert_eq!(title, "\"fix-bookmarks-author-acct\"をアーカイブしますか？");
        assert_eq!(
            body,
            "未コミットの変更（11行追加, 1行削除）\n2件の未プッシュコミット"
        );
        let mut rt = rune::Runtime::new(
            state,
            crate::view,
            (1280.0, 800.0),
            rune::Env::new(true, 1.0),
        );
        rt.frame(0.0);
        rt.click("workspace-archive-confirm");
        rt.frame(1.0 / 60.0);
        assert!(!rt.state.workspaces.iter().any(|w| w.id == "ws-paseo"));
        rt.click("workspace-archived-toast-undo");
        rt.frame(1.0 / 60.0);
        assert!(rt.state.workspaces.iter().any(|w| w.id == "ws-paseo"));
    }
}
