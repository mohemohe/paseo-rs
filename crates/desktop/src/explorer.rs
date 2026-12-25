//! Workspace file trees. Paths are relative to the checkout, with "." for its root.

use crate::sidebar_model::PullRequestHint;
use crate::{
    State,
    bridge::{BridgeCommand, ExplorerReply},
    i18n::{Lang, tr, trf},
    preferences::{OpenSource, PullRequestLocation},
    state::{
        ActiveTab, ConnectionStatus, Page, WorkspaceTab, WorkspaceTabSlot, open_workspace_tab,
    },
};
use paseo_protocol::{CheckoutDiffMode, OptionalNullable};
pub(crate) use paseo_protocol::{FileExplorerEntry as Entry, FileExplorerEntryKind as Kind};
use std::collections::{BTreeMap, BTreeSet};
use std::time::{Duration, Instant};

pub(crate) const SEARCH_DELAY: Duration = Duration::from_millis(100);

pub(crate) const ROOT: &str = ".";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Action {
    File,
    Folder,
    Open,
    Side,
    External,
    DefaultApp,
    Copy,
    Relative,
    Download,
    AddToChat,
    Rename,
    Duplicate,
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum ExplorerTab {
    Files,
    Changes,
    PullRequest,
    Plugin {
        plugin_id: String,
        panel_id: String,
        agent_id: Option<String>,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Listing {
    Loading,
    Loaded(Vec<Entry>),
    Failed(String),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Sort {
    Name,
    Modified,
    Size,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Draft {
    Create {
        parent: String,
        kind: Kind,
        text: String,
    },
    Rename {
        path: String,
        text: String,
    },
}

/// Where a comparison menu is open: both places show the same changes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChangesSurface {
    List,
    Diff,
}

/// A changed file whose changes are discarded once confirmed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingDiscard {
    /// Where to ask.
    pub(crate) surface: ChangesSurface,
    pub(crate) path: String,
    pub(crate) old_path: Option<String>,
}

#[derive(Debug)]
struct ExplorerSheet {
    target: WorkspaceTab,
    previous: ActiveTab,
    previous_pane: Option<u64>,
    temporary: bool,
}

const NO_BASE: &str =
    "比較元のブランチがありません。「未コミット」を選ぶと保留中の変更を表示できます。";

#[derive(Debug)]
pub(crate) struct Model {
    sheet: Option<ExplorerSheet>,
    changes_selected: bool,
    pull_request_selected: bool,
    pub(crate) pull_request: crate::pull_request::Pane,
    changes_request: Option<u64>,
    /// The base branch that request named.
    changes_base: OptionalNullable<String>,
    changes_fallback: bool,
    pub(crate) diff_too_large: bool,
    /// What the Changes tab compares, and whether its menu is open.
    pub(crate) comparison: CheckoutDiffMode,
    pub(crate) comparison_open: Option<ChangesSurface>,
    pub(crate) collapsed_diffs: BTreeSet<String>,
    pub(crate) changes: Option<Result<Vec<paseo_protocol::checkout::ParsedDiffFile>, String>>,
    pub(crate) listings: BTreeMap<String, Listing>,
    pub(crate) expanded: BTreeSet<String>,
    pub(crate) selected: Option<String>,
    /// The entry to scroll to once its row is listed.
    pub(crate) reveal: Option<String>,
    pub(crate) sort: Sort,
    pub(crate) show_hidden: bool,
    pub(crate) draft: Option<Draft>,
    pub(crate) pending_delete: Option<String>,
    pub(crate) pending_discard: Option<PendingDiscard>,
    pub(crate) error: Option<String>,
    pub(crate) menu: Option<(String, rune::PointerPress)>,
    pub(crate) input: rune::TextEdit,
    pub(crate) search: rune::TextEdit,
    pub(crate) matches: Vec<Entry>,
    search_due: Option<Instant>,
    search_request: Option<u64>,
    search_error: Option<String>,
    requests: BTreeMap<String, u64>,
    mutations: BTreeSet<u64>,
}

impl Default for Model {
    fn default() -> Self {
        Self {
            listings: BTreeMap::new(),
            sheet: None,
            changes_selected: false,
            pull_request_selected: false,
            pull_request: Default::default(),
            changes_request: None,
            changes_base: OptionalNullable::Missing,
            changes_fallback: false,
            diff_too_large: false,
            comparison: CheckoutDiffMode::All,
            comparison_open: None,
            pending_discard: None,
            collapsed_diffs: BTreeSet::new(),
            changes: None,
            expanded: BTreeSet::new(),
            selected: None,
            reveal: None,
            sort: Sort::Name,
            show_hidden: true,
            draft: None,
            pending_delete: None,
            error: None,
            menu: None,
            input: Default::default(),
            search: Default::default(),
            matches: vec![],
            search_due: None,
            search_request: None,
            search_error: None,
            requests: BTreeMap::new(),
            mutations: BTreeSet::new(),
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Row {
    pub(crate) path: String,
    pub(crate) name: String,
    pub(crate) kind: Kind,
    pub(crate) depth: usize,
    pub(crate) expanded: bool,
    pub(crate) loading: bool,
    pub(crate) editing: bool,
    pub(crate) error: bool,
}

fn parent(path: &str) -> &str {
    path.rsplit_once('/').map_or(ROOT, |(dir, _)| dir)
}

pub(crate) fn under(path: &str, base: &str) -> bool {
    path == base
        || path
            .strip_prefix(base)
            .is_some_and(|suffix| suffix.starts_with('/'))
}

impl Model {
    pub(crate) fn stop_changes(
        &mut self,
        workspace: &str,
        tx: Option<&std::sync::mpsc::Sender<BridgeCommand>>,
    ) {
        if self.changes_request.take().is_some()
            && let Some(tx) = tx
        {
            let _ = tx.send(BridgeCommand::ExplorerChangesUnsubscribe {
                workspace: workspace.into(),
            });
        }
    }

    /// Whether the diff was too large to list at all. Single files say so themselves.
    pub(crate) fn nothing_fits(&self) -> bool {
        self.diff_too_large && matches!(&self.changes, Some(Ok(files)) if files.is_empty())
    }

    pub(crate) fn filtering(&self) -> bool {
        !self.search.text.trim().is_empty()
    }

    pub(crate) fn search_changed(&mut self, now: Instant) {
        self.menu = None;
        self.search_request = None;
        self.search_error = None;
        self.search_due = self.filtering().then_some(now + SEARCH_DELAY);
        if !self.filtering() {
            self.matches.clear();
        }
    }

    pub(crate) fn clear_search(&mut self) {
        self.search = Default::default();
        self.search_changed(Instant::now());
    }

    pub(crate) fn empty_search_message(&self, lang: Lang) -> &str {
        if self.search_due.is_some() || self.search_request.is_some() {
            tr(lang, "ファイルを検索中…")
        } else {
            self.search_error
                .as_deref()
                .unwrap_or_else(|| tr(lang, "一致するファイルはありません"))
        }
    }

    pub(crate) fn entry(&self, path: &str) -> Option<&Entry> {
        if let Some(entry) = self.matches.iter().find(|e| e.path == path) {
            return Some(entry);
        }
        let Listing::Loaded(entries) = self.listings.get(parent(path))? else {
            return None;
        };
        entries.iter().find(|e| e.path == path)
    }

    // A reconnect can replace every ancestor listing with Failed at once.
    // Keep using the expansion state until those listings are available again.
    fn expansion_visible(&self, mut path: &str) -> bool {
        while path != ROOT {
            let dir = parent(path);
            if !self.expanded.contains(path)
                || (!self.show_hidden
                    && path
                        .rsplit('/')
                        .next()
                        .is_some_and(|name| name.starts_with('.')))
                || (matches!(self.listings.get(dir), Some(Listing::Loaded(_)))
                    && !self
                        .entry(path)
                        .is_some_and(|entry| entry.kind == Kind::Directory))
            {
                return false;
            }
            path = dir;
        }
        true
    }

    fn invalidate(&mut self, old: &str, new: Option<&str>) -> Vec<String> {
        let remap = |path: String| {
            if under(&path, old) {
                new.map(|to| format!("{to}{}", &path[old.len()..]))
            } else {
                Some(path)
            }
        };
        self.selected = self.selected.take().and_then(remap);
        self.expanded = std::mem::take(&mut self.expanded)
            .into_iter()
            .filter_map(remap)
            .collect();
        self.listings.retain(|path, _| !under(path, old));
        self.requests.retain(|path, _| !under(path, old));
        self.expanded
            .iter()
            .filter(|path| new.is_some_and(|base| under(path, base)))
            .cloned()
            .collect()
    }
}

/// Create uses an empty path as its draft key. Rename retains the original path.
pub(crate) fn visible_rows(model: &Model) -> Vec<Row> {
    if model.filtering() {
        return model
            .matches
            .iter()
            .filter(|e| model.show_hidden || !e.path.split('/').any(|part| part.starts_with('.')))
            .map(|e| {
                let edit = match &model.draft {
                    Some(Draft::Rename { path, text }) if path == &e.path => Some(text),
                    _ => None,
                };
                Row {
                    path: e.path.clone(),
                    name: edit.unwrap_or(&e.name).clone(),
                    kind: e.kind.clone(),
                    depth: 0,
                    expanded: false,
                    loading: false,
                    editing: edit.is_some(),
                    error: false,
                }
            })
            .collect();
    }
    fn walk(m: &Model, dir: &str, depth: usize, rows: &mut Vec<Row>) {
        if let Some(Draft::Create { parent, kind, text }) = &m.draft
            && parent == dir
        {
            rows.push(Row {
                path: String::new(),
                name: text.clone(),
                kind: kind.clone(),
                depth,
                expanded: false,
                loading: false,
                editing: true,
                error: false,
            });
        }
        if dir != ROOT
            && let Some(Listing::Failed(msg)) = m.listings.get(dir)
        {
            rows.push(Row {
                path: dir.into(),
                name: msg.clone(),
                kind: Kind::Directory,
                depth,
                expanded: false,
                loading: false,
                editing: false,
                error: true,
            });
            return;
        }
        let Some(Listing::Loaded(entries)) = m.listings.get(dir) else {
            return;
        };
        let mut entries: Vec<_> = entries
            .iter()
            .filter(|e| m.show_hidden || !e.name.starts_with('.'))
            .collect();
        entries.sort_by_cached_key(|e| {
            (
                e.kind == Kind::File,
                std::cmp::Reverse(match m.sort {
                    Sort::Modified => e.modified_at.as_str(),
                    _ => "",
                }),
                std::cmp::Reverse(if m.sort == Sort::Size { e.size } else { 0 }),
                e.name.to_lowercase(),
                e.name.as_str(),
            )
        });
        for e in entries {
            let expanded = e.kind == Kind::Directory && m.expanded.contains(&e.path);
            let edit = match &m.draft {
                Some(Draft::Rename { path, text }) if path == &e.path => Some(text),
                _ => None,
            };
            rows.push(Row {
                path: e.path.clone(),
                name: edit.unwrap_or(&e.name).clone(),
                kind: e.kind.clone(),
                depth,
                expanded,
                loading: matches!(m.listings.get(&e.path), Some(Listing::Loading)),
                editing: edit.is_some(),
                error: false,
            });
            if expanded {
                walk(m, &e.path, depth + 1, rows)
            }
        }
    }
    let mut rows = vec![];
    walk(model, ROOT, 0, &mut rows);
    rows
}

impl State {
    pub(crate) fn explorer_tab(&self) -> ExplorerTab {
        if self.explorer_model().is_some_and(|m| m.changes_selected) {
            return ExplorerTab::Changes;
        }
        if self.selected_pull_request().is_some()
            && !self.pull_request_in_main()
            && self
                .explorer_model()
                .is_some_and(|m| m.pull_request_selected)
        {
            return ExplorerTab::PullRequest;
        }
        self.explorer_panels
            .get(&self.selected_workspace)
            .filter(|(plugin, target)| {
                // Agent panels only get a tree after we request their exact target.
                target.agent_id.is_some()
                    || self
                        .plugin_panel(plugin, &target.panel_id, None, "explorer")
                        .is_some()
            })
            .map_or(ExplorerTab::Files, |(plugin_id, target)| {
                ExplorerTab::Plugin {
                    plugin_id: plugin_id.clone(),
                    panel_id: target.panel_id.clone(),
                    agent_id: target.agent_id.clone(),
                }
            })
    }

    pub(crate) fn selected_pull_request(&self) -> Option<&PullRequestHint> {
        self.selected_workspace()?.pull_request.as_ref()
    }

    pub(crate) fn explorer_model(&self) -> Option<&Model> {
        self.explorers.get(&self.selected_workspace)
    }

    pub(crate) fn explorer_model_mut(&mut self) -> &mut Model {
        self.explorers
            .entry(self.selected_workspace.clone())
            .or_default()
    }

    // Use the regular tab lifecycle for file subscriptions, editing and discard prompts.
    pub(crate) fn open_explorer_target(
        &mut self,
        path: &str,
        diff: bool,
        source: OpenSource,
        overlay: bool,
    ) {
        let sheet = overlay.then(|| {
            let target = if diff {
                WorkspaceTab::WorkingDiff
            } else {
                WorkspaceTab::File { path: path.into() }
            };
            let layout = self.selected_workspace_layout();
            let slot = WorkspaceTabSlot::Other(target.clone());
            ExplorerSheet {
                target,
                previous: self.active_tab.clone(),
                previous_pane: layout.map(|l| l.focused_pane_id),
                temporary: !layout.is_some_and(|l| l.panes().any(|(p, _)| p.slots.contains(&slot))),
            }
        });
        if diff {
            self.open_working_diff(path);
        } else {
            self.explorer_model_mut().selected = Some(path.into());
            self.open_file_tab_at(path, source);
        }
        self.explorer_model_mut().sheet = sheet;
    }

    /// Opens a file, or the diff at it, in the side panel even when it is open elsewhere
    /// (upstream `openWorkspaceTargetBeside`).
    pub(crate) fn open_explorer_beside(&mut self, path: &str, diff: bool) {
        if diff {
            self.move_to_side_pane(&WorkspaceTabSlot::Other(WorkspaceTab::WorkingDiff));
            self.open_working_diff(path);
        } else {
            let tab = WorkspaceTab::File { path: path.into() };
            self.move_to_side_pane(&WorkspaceTabSlot::Other(tab));
            self.explorer_model_mut().selected = Some(path.into());
            self.open_file_tab(path);
        }
    }

    /// Opens a file of the working diff, in place of the diff where that shows in a sheet.
    pub(crate) fn open_diff_file(&mut self, path: &str) {
        let sheet = self.explorer_sheet().is_some();
        if sheet {
            self.close_explorer_sheet();
        }
        self.open_explorer_target(path, false, OpenSource::DiffFiles, sheet);
    }

    pub(crate) fn explorer_sheet(&self) -> Option<&WorkspaceTab> {
        let sheet = self.explorer_model()?.sheet.as_ref()?;
        match &self.active_tab {
            ActiveTab::Other(tab) if tab == &sheet.target => Some(tab),
            _ => None,
        }
    }

    pub(crate) fn close_explorer_sheet(&mut self) {
        let Some(sheet) = self.explorer_model_mut().sheet.take() else {
            return;
        };
        if sheet.temporary {
            crate::state::close_workspace_tab(self, &sheet.target);
            if self.file_discard.is_some() {
                self.explorer_model_mut().sheet = Some(sheet);
                return;
            }
        }
        self.restore_explorer_selection(sheet);
    }

    pub(crate) fn finish_explorer_sheet_discard(&mut self, tab: &WorkspaceTab) {
        if let Some(model) = self.explorers.get_mut(&self.selected_workspace)
            && let Some(sheet) = model.sheet.take_if(|s| s.temporary && &s.target == tab)
        {
            self.restore_explorer_selection(sheet);
        }
    }

    fn restore_explorer_selection(&mut self, sheet: ExplorerSheet) {
        if let Some(id) = sheet.previous_pane {
            self.focus_pane(id);
        }
        self.active_tab = sheet.previous;
        self.sync_composer_owner();
    }

    pub(crate) fn toggle_explorer(&mut self) {
        if self.explorer_open {
            self.explorer_model_mut().sheet = None;
        }
        self.explorer_open = !self.explorer_open;
        self.ensure_explorer_root();
        self.notify_plugin_workspace();
    }

    pub(crate) fn open_explorer_agent_tabs(
        &self,
    ) -> impl Iterator<Item = &(String, crate::state::PluginPanelTarget)> {
        self.explorer_agent_tabs
            .get(&self.selected_workspace)
            .into_iter()
            .flatten()
    }

    /// Asks first when the panel has unsaved changes.
    pub(crate) fn request_explorer_agent_tab_close(
        &mut self,
        tab: &(String, crate::state::PluginPanelTarget),
    ) {
        if self.explorer_agent_panel(tab).is_some_and(|p| p.modified) {
            self.explorer_discard = Some((self.selected_workspace.clone(), tab.clone()));
        } else {
            self.close_explorer_agent_tab(tab);
        }
    }

    pub(crate) fn resolve_explorer_discard(&mut self, discard: bool) {
        if let Some((workspace, tab)) = self.explorer_discard.take()
            && discard
            && workspace == self.selected_workspace
        {
            self.close_explorer_agent_tab(&tab);
        }
    }

    pub(crate) fn explorer_agent_panel(
        &self,
        (plugin, target): &(String, crate::state::PluginPanelTarget),
    ) -> Option<&crate::state::PluginWorkspacePanelSnapshot> {
        let agent = target.agent_id.as_deref();
        self.plugin_panel(plugin, &target.panel_id, agent, "explorer")
    }

    fn close_explorer_agent_tab(&mut self, tab: &(String, crate::state::PluginPanelTarget)) {
        if let Some(tabs) = self.explorer_agent_tabs.get_mut(&self.selected_workspace) {
            tabs.remove(tab);
        }
        if self.explorer_panels.get(&self.selected_workspace) == Some(tab) {
            self.select_explorer_tab(ExplorerTab::Files);
        } else {
            self.notify_plugin_workspace();
        }
        if let Some(commands) = &self.bridge_commands {
            let (plugin_id, target) = tab;
            let _ = commands.send(BridgeCommand::PluginPanelTabClosed {
                plugin_id: plugin_id.clone(),
                tab: crate::plugin_panel::panel_tab(target, "explorer", &self.selected_workspace),
            });
        }
    }

    /// Whether a pane beside the explorer has the pull request; it is never in both.
    pub(crate) fn pull_request_in_main(&self) -> bool {
        let tab = WorkspaceTabSlot::Other(WorkspaceTab::PullRequest);
        self.selected_workspace_layout()
            .is_some_and(|layout| layout.panes().any(|(pane, _)| pane.slots.contains(&tab)))
    }

    /// Shows the pull request where the user wants it, or where it already is (upstream
    /// `openWorkspacePullRequest`). A narrow window has room for the explorer only.
    pub(crate) fn open_pull_request(&mut self, narrow: bool) {
        let location = self.settings.pull_request_location;
        if !self.pull_request_in_main() && (narrow || location == PullRequestLocation::Explorer) {
            return self.select_explorer_tab(ExplorerTab::PullRequest);
        }
        if self.explorer_tab() == ExplorerTab::PullRequest {
            self.select_explorer_tab(ExplorerTab::Files);
        }
        if narrow && self.explorer_open {
            self.toggle_explorer();
        }
        if location == PullRequestLocation::Side {
            self.focus_side_pane_for(&WorkspaceTabSlot::Other(WorkspaceTab::PullRequest));
        }
        open_workspace_tab(self, WorkspaceTab::PullRequest);
    }

    pub(crate) fn select_explorer_tab(&mut self, tab: ExplorerTab) {
        let model = self.explorer_model_mut();
        model.menu = None;
        model.changes_selected = tab == ExplorerTab::Changes;
        model.pull_request_selected = tab == ExplorerTab::PullRequest;
        match tab {
            ExplorerTab::Files | ExplorerTab::Changes | ExplorerTab::PullRequest => {
                self.explorer_panels.remove(&self.selected_workspace);
            }
            ExplorerTab::Plugin {
                plugin_id,
                panel_id,
                agent_id,
            } => {
                let target = crate::state::PluginPanelTarget { panel_id, agent_id };
                if target.agent_id.is_some() {
                    self.explorer_agent_tabs
                        .entry(self.selected_workspace.clone())
                        .or_default()
                        .insert((plugin_id.clone(), target.clone()));
                }
                self.explorer_panels
                    .insert(self.selected_workspace.clone(), (plugin_id, target));
            }
        }
        self.ensure_explorer_root();
        self.notify_plugin_workspace();
    }

    pub(crate) fn ensure_explorer_root(&mut self) {
        self.sync_changes();
        if self.explorer_open
            && self.explorer_tab() == ExplorerTab::Files
            && self.selected_workspace().is_some()
        {
            self.ensure_directory(ROOT);
            self.load_visible_expansions(false);
        }
    }

    pub(crate) fn reconnect_explorer(&mut self) {
        if let Some(m) = self.explorers.get_mut(&self.selected_workspace) {
            m.changes_request = None;
        }
        self.sync_changes();
        if self.explorer_open
            && self.explorer_tab() == ExplorerTab::Files
            && self.selected_workspace().is_some()
        {
            self.ensure_directory(ROOT);
            self.load_visible_expansions(true);
            self.search_explorer();
        }
    }

    fn load_visible_expansions(&mut self, retry_failed: bool) {
        let Some(m) = self.explorer_model() else {
            return;
        };
        let paths: Vec<_> = m
            .expanded
            .iter()
            .filter(|path| match m.listings.get(*path) {
                None => true,
                Some(Listing::Failed(_)) => retry_failed,
                _ => false,
            })
            .filter(|path| m.expansion_visible(path))
            .cloned()
            .collect();
        for path in paths {
            self.ensure_directory(&path);
        }
    }

    pub(crate) fn ensure_directory(&mut self, path: &str) {
        if !matches!(
            self.explorer_model_mut().listings.get(path),
            Some(Listing::Loading | Listing::Loaded(_))
        ) {
            self.list_explorer(&self.selected_workspace.clone(), path);
        }
    }

    fn list_explorer(&mut self, id: &str, path: &str) {
        if !self.live_mode {
            return;
        }
        let Some(ws) = self.workspaces.iter().find(|w| w.id == id) else {
            return;
        };
        self.explorer_generation += 1;
        let generation = self.explorer_generation;
        let command = BridgeCommand::ExplorerList {
            workspace: id.into(),
            cwd: ws.path.clone(),
            path: path.into(),
            generation,
        };
        let m = self.explorers.entry(id.into()).or_default();
        m.requests.insert(path.into(), generation);
        m.listings.insert(path.into(), Listing::Loading);
        if !self
            .bridge_commands
            .as_ref()
            .is_some_and(|tx| tx.send(command).is_ok())
        {
            let error = tr(self.settings.lang(), "デーモンが利用できません");
            self.apply_explorer(id, path, generation, Err(error.into()));
        }
    }

    pub(crate) fn poll_explorer_search(&mut self, now: Instant) -> bool {
        if self
            .explorer_model()
            .and_then(|m| m.search_due)
            .is_some_and(|due| now >= due)
        {
            self.search_explorer();
            return true;
        }
        false
    }

    fn search_explorer(&mut self) {
        let Some(ws) = self.selected_workspace() else {
            return;
        };
        let Some(m) = self.explorer_model().filter(|m| m.filtering()) else {
            return;
        };
        let generation = self.explorer_generation + 1;
        let command = BridgeCommand::ExplorerSearch {
            workspace: ws.id.clone(),
            cwd: ws.path.clone(),
            query: m.search.text.trim().to_owned(),
            generation,
        };
        self.explorer_generation = generation;
        let sent = self
            .bridge_commands
            .as_ref()
            .is_some_and(|tx| tx.send(command).is_ok());
        let lang = self.settings.lang();
        let m = self.explorer_model_mut();
        m.search_due = None;
        m.search_request = sent.then_some(generation);
        m.search_error = None;
        if !sent {
            m.matches.clear();
            m.search_error = Some(tr(lang, "デーモンが利用できません").into());
        }
    }

    /// Shows a workspace-relative folder in the Files panel (upstream `openInlineDirectory`:
    /// `revealDirectory` then the explorer sidebar in its files view).
    pub(crate) fn reveal_explorer_folder(&mut self, path: &str) {
        self.page = Page::Workspace;
        self.explorer_open = true;
        self.select_explorer_tab(ExplorerTab::Files);
        self.reveal_explorer_directory(path);
    }

    /// Shows a file or folder of the workspace in the Files panel.
    pub(crate) fn reveal_explorer_entry(&mut self, path: &str, directory: bool) {
        let folder = if directory { path } else { parent(path) };
        // The entry may be newer than the listings on its way.
        let workspace = self.selected_workspace.clone();
        let mut at = folder;
        loop {
            let listing = self.explorer_model_mut().listings.get(at);
            if matches!(listing, Some(Listing::Loaded(_))) {
                self.list_explorer(&workspace, at);
            }
            if at == ROOT {
                break;
            }
            at = parent(at);
        }
        self.reveal_explorer_folder(folder);
        let m = self.explorer_model_mut();
        m.selected = Some(path.into());
        m.reveal = Some(path.into());
        // A hidden entry has no row otherwise.
        m.show_hidden |= path != ROOT && path.split('/').any(|part| part.starts_with('.'));
    }

    fn reveal_explorer_directory(&mut self, mut path: &str) {
        let m = self.explorer_model_mut();
        m.clear_search();
        m.selected = Some(path.into());
        while path != ROOT {
            self.explorer_model_mut().expanded.insert(path.into());
            self.ensure_directory(path);
            path = parent(path);
        }
        self.ensure_directory(ROOT);
    }

    pub(crate) fn explorer_press_row(&mut self, path: &str) {
        let m = self.explorer_model_mut();
        if m.entry(path).is_some_and(|e| e.kind == Kind::Directory) {
            if m.filtering() {
                self.reveal_explorer_directory(path);
                return;
            }
            if !m.expanded.remove(path) {
                m.expanded.insert(path.into());
                self.ensure_directory(path);
                self.load_visible_expansions(false);
            }
        } else {
            m.selected = Some(path.into());
            self.open_file_tab_at(path, OpenSource::ExplorerFiles);
        }
    }

    /// Shows the changes as the composer's diff pill does: the explorer lists them, and beside
    /// an open explorer the diff itself opens (upstream `openComposerChanges`).
    pub(crate) fn open_changes(&mut self) {
        if self.explorer_open && self.narrow_window.get() != Some(true) {
            return self.open_working_diff("");
        }
        self.explorer_open = true;
        self.select_explorer_tab(ExplorerTab::Changes);
    }

    /// The comparison in use. A daemon without `checkoutDiffAll` cannot show every change.
    pub(crate) fn diff_comparison(&self) -> CheckoutDiffMode {
        let chosen = self
            .explorer_model()
            .map_or(CheckoutDiffMode::All, |m| m.comparison);
        if chosen == CheckoutDiffMode::All && !self.host_supports("checkoutDiffAll") {
            return CheckoutDiffMode::Uncommitted;
        }
        chosen
    }

    /// The checkout's base branch, as its diff and review name it (upstream `useWorkingDiff`).
    pub(crate) fn diff_base_ref(&self) -> Option<&str> {
        let git = self.selected_workspace()?.git.as_ref()?;
        let base = if self.host_supports("diffSubscription") {
            git.comparison_base_ref.as_value().map(String::as_str)
        } else {
            git.base_ref.as_deref()
        };
        base.map(str::trim).filter(|base| !base.is_empty())
    }

    /// The base branch a diff request names, null when the checkout has none to compare with.
    /// The host picks its own when it is an older one or the status is not known yet.
    fn requested_base_ref(&self) -> OptionalNullable<String> {
        if !self.host_supports("diffSubscription")
            || self.diff_comparison() == CheckoutDiffMode::Uncommitted
        {
            return OptionalNullable::Missing;
        }
        self.selected_workspace()
            .and_then(|workspace| workspace.git.as_ref())
            .map(|git| git.comparison_base_ref.clone())
            .unwrap_or_default()
    }

    pub(crate) fn select_diff_comparison(&mut self, comparison: CheckoutDiffMode) {
        let m = self.explorer_model_mut();
        m.comparison_open = None;
        if m.comparison != comparison {
            m.comparison = comparison;
            m.changes = None;
            m.diff_too_large = false;
            self.refresh_changes();
        }
    }

    /// The comparison that has something to show when the current one is empty.
    pub(crate) fn other_comparison(&self) -> Option<CheckoutDiffMode> {
        let git = self.selected_workspace()?.git.as_ref()?;
        if self.prefs.hides_whitespace() {
            return None;
        }
        match self.diff_comparison() {
            CheckoutDiffMode::Base if git.is_dirty => Some(CheckoutDiffMode::Uncommitted),
            CheckoutDiffMode::Uncommitted if git.ahead_of_base > 0 => Some(CheckoutDiffMode::Base),
            _ => None,
        }
    }

    pub(crate) fn toggle_diff_whitespace(&mut self) {
        self.prefs.toggle_whitespace();
        let m = self.explorer_model_mut();
        m.changes = None;
        m.diff_too_large = false;
        self.refresh_changes();
    }

    pub(crate) fn can_discard_changes(&self) -> bool {
        matches!(self.connection, ConnectionStatus::Connected { .. })
            && self.host_supports("checkoutDiscardChanges")
            && self.diff_comparison() == CheckoutDiffMode::Uncommitted
    }

    pub(crate) fn request_discard(&mut self, pending: PendingDiscard) {
        if self.can_discard_changes() {
            self.explorer_model_mut().pending_discard = Some(pending);
        }
    }

    pub(crate) fn confirm_discard_changes(&mut self) {
        let m = self.explorer_model_mut();
        if let Some(PendingDiscard { path, old_path, .. }) = m.pending_discard.take()
            && self.can_discard_changes()
        {
            // A new file may have taken the old path; its changes are listed on their own.
            let old_path = old_path.filter(|old| {
                !matches!(
                    self.explorer_model().and_then(|m| m.changes.as_ref()),
                    Some(Ok(files)) if files.iter().any(|file| file.path == *old)
                )
            });
            self.mutate_explorer(
                |workspace, cwd, generation| BridgeCommand::ExplorerDiscard {
                    workspace,
                    cwd,
                    path,
                    old_path,
                    generation,
                },
            );
        }
    }

    pub(crate) fn open_working_diff(&mut self, path: &str) {
        self.explorer_model_mut().collapsed_diffs.remove(path);
        if self.opens_beside(OpenSource::Diffs) {
            self.focus_side_pane_for(&WorkspaceTabSlot::Other(WorkspaceTab::WorkingDiff));
        }
        open_workspace_tab(self, WorkspaceTab::WorkingDiff);
    }

    pub(crate) fn toggle_diff_file(&mut self, path: &str) {
        let collapsed = &mut self.explorer_model_mut().collapsed_diffs;
        if !collapsed.remove(path) {
            collapsed.insert(path.into());
        }
    }

    pub(crate) fn next_explorer_generation(&mut self) -> u64 {
        self.explorer_generation += 1;
        self.explorer_generation
    }

    // Every visible pane shares the explorer's snapshot.
    pub(crate) fn sync_changes(&mut self) {
        if !self.live_mode {
            return;
        }
        self.sync_pull_request();
        self.sync_children();
        let needed = self.page == Page::Workspace
            && self.is_connected()
            && ((self.explorer_open && self.explorer_tab() == ExplorerTab::Changes)
                || self.selected_workspace_layout().is_some_and(|layout| {
                    layout.panes().any(|(pane, _)| {
                        matches!(
                            pane.selected,
                            Some(WorkspaceTabSlot::Other(WorkspaceTab::WorkingDiff))
                        )
                    })
                }));
        for (id, model) in &mut self.explorers {
            if !needed || *id != self.selected_workspace {
                model.stop_changes(id, self.bridge_commands.as_ref());
            }
        }
        // Comments are kept per base branch; lines compared with another one must not stand in,
        // even while no pane shows them.
        let base = self.requested_base_ref();
        if let Some(m) = self.explorers.get_mut(&self.selected_workspace)
            && m.changes_base != base
        {
            m.changes_request = None;
            m.changes_base = base;
            m.changes = None;
            m.diff_too_large = false;
        }
        if needed
            && self
                .explorer_model()
                .is_none_or(|m| m.changes_request.is_none())
        {
            self.refresh_changes();
        }
    }

    fn refresh_changes(&mut self) {
        if !self.live_mode {
            return;
        }
        let Some(cwd) = self.selected_workspace().map(|ws| ws.path.clone()) else {
            return;
        };
        self.explorer_generation += 1;
        let generation = self.explorer_generation;
        let workspace = self.selected_workspace.clone();
        let mode = self.diff_comparison();
        let base_ref = self.requested_base_ref();
        let ignore_whitespace = self.prefs.hides_whitespace();
        let m = self.explorer_model_mut();
        m.changes_request = Some(generation);
        m.changes_base.clone_from(&base_ref);
        m.changes_fallback = false;
        if base_ref.is_null() {
            // Upstream `checkoutDiffComparisonError`.
            m.diff_too_large = false;
            m.changes = Some(Err(NO_BASE.into()));
            if let Some(tx) = &self.bridge_commands {
                let _ = tx.send(BridgeCommand::ExplorerChangesUnsubscribe { workspace });
            }
            self.sync_review();
            return;
        }
        let command = BridgeCommand::ExplorerChanges {
            workspace: workspace.clone(),
            cwd,
            mode,
            base_ref: base_ref.into_option(),
            ignore_whitespace,
            generation,
        };
        if !self
            .bridge_commands
            .as_ref()
            .is_some_and(|tx| tx.send(command).is_ok())
        {
            let error = tr(self.settings.lang(), "デーモンが利用できません");
            self.apply_explorer(&workspace, ROOT, generation, Err(error.into()));
        }
    }

    pub(crate) fn explorer_refresh(&mut self) {
        if self.explorer_tab() == ExplorerTab::Changes {
            self.refresh_changes();
            return;
        }
        let id = self.selected_workspace.clone();
        let m = self.explorer_model_mut();
        let expanded: BTreeSet<_> = m
            .expanded
            .iter()
            .filter(|path| m.expansion_visible(path))
            .cloned()
            .collect();
        for path in m.expanded.difference(&expanded) {
            m.listings.remove(path);
            m.requests.remove(path);
        }
        self.search_explorer();
        self.list_explorer(&id, ROOT);
        for path in expanded {
            self.list_explorer(&id, &path);
        }
    }

    pub(crate) fn explorer_cycle_sort(&mut self) {
        let m = self.explorer_model_mut();
        m.sort = match m.sort {
            Sort::Name => Sort::Modified,
            Sort::Modified => Sort::Size,
            Sort::Size => Sort::Name,
        };
    }

    pub(crate) fn explorer_toggle_hidden(&mut self) {
        let m = self.explorer_model_mut();
        m.show_hidden = !m.show_hidden;
        if m.show_hidden {
            self.load_visible_expansions(false);
        }
    }

    pub(crate) fn explorer_can_edit(&self) -> bool {
        matches!(self.connection, ConnectionStatus::Connected { .. })
            && self.host_supports("fsEntryOps")
    }

    pub(crate) fn explorer_can_duplicate(&self) -> bool {
        matches!(self.connection, ConnectionStatus::Connected { .. })
            && self.host_supports("fsEntryDuplicate")
    }

    pub(crate) fn explorer_begin_create(&mut self, anchor: &str, kind: Kind) {
        if !self.explorer_can_edit() {
            return;
        }
        let m = self.explorer_model_mut();
        let dir = if anchor.is_empty() {
            ROOT
        } else if m.entry(anchor).is_some_and(|e| e.kind == Kind::File) {
            parent(anchor)
        } else {
            anchor
        };
        if m.filtering() {
            self.reveal_explorer_directory(dir);
        }
        let m = self.explorer_model_mut();
        if dir != ROOT {
            m.expanded.insert(dir.into());
        }
        m.input = Default::default();
        m.draft = Some(Draft::Create {
            parent: dir.into(),
            kind,
            text: String::new(),
        });
        self.ensure_directory(dir);
    }

    pub(crate) fn explorer_begin_rename(&mut self, path: &str) {
        if !self.explorer_can_edit() {
            return;
        }
        let text = path.rsplit('/').next().unwrap_or(path).to_owned();
        let m = self.explorer_model_mut();
        m.input = rune::TextEdit::new(&text);
        m.input.set_selection(0, text.len());
        m.draft = Some(Draft::Rename {
            path: path.into(),
            text,
        });
    }

    pub(crate) fn explorer_draft_edit(&mut self, value: String) {
        if let Some(Draft::Create { text, .. } | Draft::Rename { text, .. }) =
            &mut self.explorer_model_mut().draft
        {
            *text = value;
        }
    }

    pub(crate) fn explorer_draft_cancel(&mut self) {
        self.explorer_model_mut().draft = None;
    }

    pub(crate) fn explorer_draft_submit(&mut self) {
        let Some(draft) = self.explorer_model_mut().draft.take() else {
            return;
        };
        if !self.explorer_can_edit() {
            return;
        }
        let name = match &draft {
            Draft::Create { text, .. } | Draft::Rename { text, .. } => text.trim().to_owned(),
        };
        if name.is_empty() {
            return;
        }
        self.mutate_explorer(|workspace, cwd, generation| match draft {
            Draft::Create {
                parent: path, kind, ..
            } => BridgeCommand::ExplorerCreate {
                workspace,
                cwd,
                generation,
                path,
                kind,
                name,
            },
            Draft::Rename { path, .. } => BridgeCommand::ExplorerRename {
                workspace,
                cwd,
                generation,
                path,
                name,
            },
        });
    }

    pub(crate) fn explorer_download(&mut self, path: &str) {
        if !self.live_mode {
            return;
        }
        let Some(workspace) = self.explorer_workspace() else {
            return;
        };
        let path = path.to_owned();
        let name = path.rsplit('/').next().unwrap_or_default().to_owned();
        crate::file_dialog::open(
            self,
            move || rfd::FileDialog::new().set_file_name(name).save_file(),
            move |state, destination| state.explorer_download_to(workspace, &path, destination),
        );
    }

    fn explorer_download_to(
        &mut self,
        workspace: (String, String),
        path: &str,
        destination: std::path::PathBuf,
    ) {
        // A path outside the workspace is read from its filesystem root or from home.
        let root = if path.starts_with('~') {
            Some("~".to_owned())
        } else {
            crate::sidebar_actions::filesystem_root(path)
        };
        self.mutate_explorer_of(workspace, |workspace, cwd, generation| {
            BridgeCommand::ExplorerDownload {
                workspace,
                cwd: root.unwrap_or(cwd),
                generation,
                path: path.into(),
                destination,
            }
        });
    }

    pub(crate) fn explorer_duplicate(&mut self, path: &str) {
        if self.explorer_can_duplicate() {
            self.mutate_explorer(
                |workspace, cwd, generation| BridgeCommand::ExplorerDuplicate {
                    workspace,
                    cwd,
                    generation,
                    path: path.into(),
                },
            );
        }
    }

    pub(crate) fn explorer_request_delete(&mut self, path: &str) {
        if self.explorer_can_edit() {
            self.explorer_model_mut().pending_delete = Some(path.into());
        }
    }

    pub(crate) fn explorer_cancel_delete(&mut self) {
        self.explorer_model_mut().pending_delete = None;
    }

    pub(crate) fn explorer_confirm_delete(&mut self) {
        if let Some(path) = self.explorer_model_mut().pending_delete.take()
            && self.explorer_can_edit()
        {
            self.mutate_explorer(|workspace, cwd, generation| BridgeCommand::ExplorerDelete {
                workspace,
                cwd,
                generation,
                path,
            });
        }
    }

    pub(crate) fn explorer_chat_target(&self) -> bool {
        use crate::state::{ActiveTab, WorkspaceTab};
        matches!(
            self.active_tab,
            ActiveTab::Agent | ActiveTab::Other(WorkspaceTab::NewAgent { .. })
        ) && self.workspace_composer_key().is_some()
    }

    pub(crate) fn explorer_add_to_chat(&mut self, path: &str) {
        if self.explorer_chat_target()
            && let Some(key) = self.workspace_composer_key()
        {
            crate::composer::attach_workspace_file(
                self,
                &key,
                path,
                crate::composer::WorkspaceFileSelection::WholeFile,
            );
        }
    }

    pub(crate) fn explorer_external_label(&self, directory: bool) -> Option<String> {
        if !self.row_actions.local {
            return None;
        }
        let editor = crate::sidebar_actions::preferred_editor(self)?;
        let lang = self.settings.lang();
        // The file launcher reveals in the file manager for non-code targets.
        Some(if !directory && crate::editors::reveals_files(&editor.id) {
            trf(lang, "{0}で表示", &[crate::editors::FILE_MANAGER.1])
        } else {
            trf(lang, "{0}で開く", &[&editor.label])
        })
    }

    pub(crate) fn explorer_open_default_app(&mut self, path: &str) {
        if !self.row_actions.local {
            return;
        }
        let path = self.explorer_copy_path(path, false);
        if !self.live_mode {
            self.outgoing_actions
                .push(crate::state::MockOutgoingAction::OpenFileRequested {
                    editor_id: None,
                    path,
                });
            return;
        }
        // Only this explicit action uses the default application. Timeline links use
        // open_file, which intentionally reveals files without a code editor.
        let (send, receive) = std::sync::mpsc::channel();
        let lang = self.settings.lang();
        let worker = std::thread::Builder::new()
            .name("paseo-desktop-open-default".into())
            .spawn(move || {
                let result = crate::editors::resolve_file(lang, None, &path)
                    .and_then(|file| crate::editors::open_default_app(&file));
                let _ = send.send(result);
            });
        match worker {
            Ok(_) => self.pending_editors.push(receive),
            Err(error) => self.explorer_model_mut().error = Some(error.to_string()),
        }
    }

    pub(crate) fn explorer_open_external(&mut self, path: &str, directory: bool) {
        if !self.row_actions.local {
            return;
        }
        let Some(editor_id) = crate::sidebar_actions::preferred_editor(self).map(|e| e.id.clone())
        else {
            return;
        };
        let path = self.explorer_copy_path(path, false);
        if !directory {
            crate::sidebar_actions::open_file_external(self, path, None);
        } else if !self.live_mode {
            self.outgoing_actions
                .push(crate::state::MockOutgoingAction::OpenInEditorRequested {
                    editor_id,
                    path,
                    file: None,
                });
        } else {
            match crate::editors::launch(self.settings.lang(), &editor_id, &path, None) {
                Ok(result) => self.pending_editors.push(result),
                Err(error) => self.explorer_model_mut().error = Some(error),
            }
        }
    }

    pub(crate) fn explorer_actions(&self, kind: Option<&Kind>, external: bool) -> Vec<Action> {
        use Action::*;
        let mut items = vec![];
        let edit = self.explorer_can_edit();
        if edit {
            items.extend([File, Folder]);
        }
        let Some(kind) = kind else { return items };
        if *kind == Kind::File {
            items.push(Open);
            if self.narrow_window.get() != Some(true) {
                items.push(Side);
            }
            if self.row_actions.local {
                items.push(DefaultApp);
            }
        }
        if external {
            items.push(External);
        }
        items.extend([Copy, Relative]);
        if *kind == Kind::File {
            items.push(Download);
            if self.explorer_chat_target() {
                items.push(AddToChat);
            }
        }
        if edit {
            items.push(Rename);
        }
        if self.explorer_can_duplicate() {
            items.push(Duplicate);
        }
        if edit {
            items.push(Delete);
        }
        items
    }

    /// Pass the result to Rune’s tx.copy in the menu callback.
    pub(crate) fn explorer_copy_path(&self, path: &str, relative: bool) -> String {
        if relative {
            return path.into();
        }
        self.selected_workspace().map_or_else(String::new, |ws| {
            std::path::Path::new(&ws.path)
                .join(path)
                .to_string_lossy()
                .into_owned()
        })
    }

    /// The ID and the directory of the selected workspace.
    fn explorer_workspace(&self) -> Option<(String, String)> {
        let workspace = self.selected_workspace()?;
        Some((workspace.id.clone(), workspace.path.clone()))
    }

    fn mutate_explorer(&mut self, make: impl FnOnce(String, String, u64) -> BridgeCommand) {
        if self.live_mode
            && let Some(workspace) = self.explorer_workspace()
        {
            self.mutate_explorer_of(workspace, make);
        }
    }

    fn mutate_explorer_of(
        &mut self,
        (workspace, cwd): (String, String),
        make: impl FnOnce(String, String, u64) -> BridgeCommand,
    ) {
        let generation = self.explorer_generation + 1;
        let command = make(workspace.clone(), cwd, generation);
        self.explorer_generation = generation;
        let sent = self
            .bridge_commands
            .as_ref()
            .is_some_and(|tx| tx.send(command).is_ok());
        let lang = self.settings.lang();
        let m = self.explorers.entry(workspace).or_default();
        if sent {
            m.error = None;
            m.mutations.insert(generation);
        } else {
            m.error = Some(tr(lang, "デーモンが利用できません").into());
        }
    }

    pub(crate) fn fail_explorer(&mut self, message: &str) {
        for m in self.explorers.values_mut() {
            m.pull_request.fail(message);
            if m.search_request.take().is_some() {
                m.matches.clear();
                m.search_error = Some(message.into());
            }
            if m.changes_request.take().is_some() {
                m.changes = Some(Err(message.into()));
            }
            for path in std::mem::take(&mut m.requests).into_keys() {
                m.listings.insert(path, Listing::Failed(message.into()));
            }
            if !m.mutations.is_empty() {
                m.mutations.clear();
                m.error = Some(message.into());
            }
        }
    }

    pub(crate) fn apply_explorer(
        &mut self,
        id: &str,
        path: &str,
        generation: u64,
        result: Result<ExplorerReply, String>,
    ) {
        if matches!(result, Ok(ExplorerReply::CheckoutUpdated)) {
            if id == self.selected_workspace
                && self
                    .explorer_model()
                    .is_some_and(|m| m.changes_request.is_some() && m.changes_fallback)
            {
                self.refresh_changes();
            }
            return;
        }
        let Some(result) = self.apply_pull_request(id, generation, result) else {
            return;
        };
        let Some(m) = self.explorers.get_mut(id) else {
            return;
        };
        if m.changes_request == Some(generation) {
            m.changes = Some(match result {
                Ok(ExplorerReply::Changes {
                    mut files,
                    diff_too_large,
                    subscribed,
                }) => {
                    for file in &mut files {
                        crate::diff_highlight::enrich(file);
                    }
                    m.changes_fallback = !subscribed;
                    m.diff_too_large = diff_too_large;
                    Ok(files)
                }
                Err(message) => {
                    m.diff_too_large = false;
                    m.changes_fallback = true;
                    Err(message)
                }
                _ => return,
            });
            self.sync_review();
            return;
        }
        if m.search_request == Some(generation) {
            m.search_request = None;
            m.matches.clear();
            match result {
                Ok(ExplorerReply::Matches(entries)) => {
                    m.matches = entries
                        .into_iter()
                        .map(|entry| Entry {
                            name: entry.path.rsplit('/').next().unwrap_or_default().to_owned(),
                            path: entry.path,
                            kind: match entry.kind {
                                paseo_protocol::DirectorySuggestionKind::File => Kind::File,
                                paseo_protocol::DirectorySuggestionKind::Directory => {
                                    Kind::Directory
                                }
                            },
                            size: 0,
                            modified_at: String::new(),
                        })
                        .collect();
                }
                Err(message) => m.search_error = Some(message),
                _ => return,
            }
            return;
        }
        if m.requests.get(path) == Some(&generation) {
            m.requests.remove(path);
            m.listings.insert(
                path.into(),
                match result {
                    Ok(ExplorerReply::Listed(entries)) => Listing::Loaded(entries),
                    Err(message) => Listing::Failed(message),
                    _ => return,
                },
            );
            return;
        }
        if !m.mutations.remove(&generation) {
            return;
        }
        let mut descendants = vec![];
        let dir = match result {
            Err(message) => {
                m.error = Some(message);
                return;
            }
            Ok(ExplorerReply::Created(new)) => {
                m.selected = Some(new);
                path
            }
            Ok(ExplorerReply::Renamed(new)) => {
                descendants = m.invalidate(path, Some(&new));
                self.rename_file_tabs(id, path, &new);
                parent(path)
            }
            Ok(ExplorerReply::Deleted) => {
                m.invalidate(path, None);
                parent(path)
            }
            Ok(ExplorerReply::Duplicated(_)) => parent(path),
            Ok(ExplorerReply::Discarded(old_path)) => {
                // A subscription reports the new changes by itself.
                let refresh = m.changes_request.is_some() && m.changes_fallback;
                let mut listed: BTreeSet<_> = [Some(path), old_path.as_deref()]
                    .into_iter()
                    .flatten()
                    .map(|path| parent(path).to_owned())
                    .collect();
                listed.retain(|dir| m.listings.contains_key(dir));
                if refresh && id == self.selected_workspace {
                    self.refresh_changes();
                }
                for dir in listed {
                    self.list_explorer(id, &dir);
                }
                return;
            }
            Ok(_) => return,
        };
        self.list_explorer(id, dir);
        if id == self.selected_workspace {
            self.search_explorer();
        }
        for path in descendants {
            self.list_explorer(id, &path);
        }
    }
}

#[cfg(test)]
#[path = "explorer_tests.rs"]
mod tests;
